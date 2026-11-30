use liquid_glass_core::{
    Raster, Renderer, Size,
    frame::Frame,
    interaction::Glow,
    overlay::{Appearance, Fill, composite_fill, composite_glow},
    raster::{Scale, Viewport},
    scene::Shape,
};

fn assert_pixel_close(actual: [f32; 4], expected: [f32; 4]) {
    for (actual, expected) in actual.into_iter().zip(expected) {
        assert!((actual - expected).abs() < 2.0e-6, "{actual} != {expected}");
    }
}

#[test]
fn pressed_fill_blends_in_linear_light_with_premultiplied_alpha() {
    let size = Size::new(4, 1).unwrap();
    let white = [0.5; 4]; // Half-transparent white in premultiplied sRGB.
    let mut image = [white; 4];
    composite_fill(
        size,
        &mut image,
        &[-0.2, 0.5, 1.0, 1.2],
        Appearance::Light,
        Fill::Pressed,
    )
    .unwrap();

    // The light appearance overlays black at 25/255 opacity, scaled by coverage.
    for (pixel, coverage) in image.into_iter().zip([0.0, 0.5, 1.0, 1.0]) {
        let fill_alpha: f32 = coverage * 25.0 / 255.0;
        let remaining_white = 0.5 * (1.0 - fill_alpha);
        let out_alpha = fill_alpha + remaining_white;
        let out_rgb = out_alpha * (1.055 * (remaining_white / out_alpha).powf(1.0 / 2.4) - 0.055);
        assert_pixel_close(pixel, [out_rgb, out_rgb, out_rgb, out_alpha]);
    }
}

#[test]
fn glow_coverage_and_logical_offset_match_at_both_raster_scales() {
    let background = [0.25, 0.25, 0.25, 1.0];
    let [one, two] = [Scale::One, Scale::Two].map(|scale| {
        let viewport = Viewport::new(64, 64, scale).unwrap();
        let pixels = viewport.pixels();
        let factor = scale.factor();
        let mut image = vec![background; pixels.pixels()];
        let mut mask = vec![1.0; pixels.pixels()];
        let index = |x: u32, y: u32| (y * pixels.width + x) as usize;
        let (x, y) = (13 * factor, 17 * factor);
        let center = viewport.pixel_center(x, y).unwrap();
        let origin = [10.0, 12.0];
        let glow = Glow {
            opacity: 0.8,
            big_opacity: 0.0,
            scale: 1.0,
            diameter: 8.0,
            position: [center[0] - origin[0], center[1] - origin[1]],
        };
        mask[index(x + factor, y)] = 0.0;
        composite_glow(pixels, &mut image, &mask, Appearance::Dark, &glow, origin, scale).unwrap();

        let center = image[index(x, y)];
        let left = image[index(x - factor, y)];
        assert!(center[0] > background[0] && left[0] > background[0]);
        assert_eq!(image[index(x + factor, y)], background);
        assert_eq!(*image.last().unwrap(), background);
        [center, left]
    });
    for (one, two) in one.into_iter().zip(two) {
        assert_pixel_close(one, two);
    }
}

#[test]
fn frame_interaction_converts_point_distances_to_pixel_coverage() {
    let viewport = Viewport::new(2, 1, Scale::Two).unwrap();
    let size = viewport.pixels();
    let mut renderer = Renderer::new(size).unwrap();
    let empty = [0.0; 4];
    let original = Frame::new(viewport, vec![empty; size.pixels()]).unwrap();
    let mut frame = original.clone();
    let distances = [-0.25, 0.0, 0.125, 0.25];
    let rgba: Vec<_> = distances
        .into_iter()
        .chain(distances)
        .flat_map(|distance| [distance, 0.0, 0.0, 1.0])
        .collect();
    let shape = Shape::Field(Raster { size, rgba: &rgba });
    frame
        .interact(&mut renderer, shape, Appearance::Dark, Fill::Pressed, None)
        .unwrap();

    // At 2× these four distances cover 100%, 50%, 25% and 0% of a pixel.
    for row in frame.pixels().chunks_exact(size.width as usize) {
        for (&pixel, coverage) in row.iter().zip([1.0, 0.5, 0.25, 0.0]) {
            assert_pixel_close(pixel, [coverage * 25.0 / 255.0; 4]);
        }
    }
    assert_eq!(original.pixels(), &[empty; 8]);
}
