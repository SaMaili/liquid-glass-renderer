use liquid_glass_core::{
    Size,
    material::{
        BackgroundStyle,
        recipe::{LayerEffects, RecipeRole, SdrRecipe},
        spec::Dimensions,
    },
    overlay::Appearance,
    scene::MaterialKind,
};

fn clear_recipe() -> SdrRecipe {
    SdrRecipe {
        role: RecipeRole::Clear,
        appearance: Appearance::Light,
        dimensions: Dimensions {
            minimum: Some(32.0),
            largest_area_minimum: Some(32.0),
        },
        diffusion: 0.5,
        tint: None,
        style: BackgroundStyle::default(),
    }
}

fn uniform(data: &[u8], offset: usize) -> f32 {
    f32::from_ne_bytes(data[offset..offset + 4].try_into().unwrap())
}

#[test]
fn material_transition_interpolates_color_coefficients_and_keeps_both_blur_requirements() {
    let pixels = Size::new(64, 48).unwrap();
    let plain = SdrRecipe {
        style: BackgroundStyle {
            key_fill_amount: Some(0.25),
            ..BackgroundStyle::default()
        },
        ..clear_recipe()
    }
    .build_for_raster(pixels, 1.0, None)
    .unwrap();
    let tinted = SdrRecipe {
        tint: Some([1.0, 0.0, 0.0, 0.5]),
        style: BackgroundStyle {
            key_fill_amount: Some(0.75),
            ..BackgroundStyle::default()
        },
        ..clear_recipe()
    }
    .build_with_layer_effects(
        pixels,
        1.0,
        None,
        LayerEffects {
            blur_radius: Some(24.0),
            ..LayerEffects::default()
        },
    )
    .unwrap();
    assert!(tinted.blur_levels > plain.blur_levels);

    let middle = plain.lerp(&tinted, 0.5).unwrap();
    assert_eq!(middle.blur_levels, tinted.blur_levels);
    assert_eq!(tinted.lerp(&plain, 0.5).unwrap().blur_levels, tinted.blur_levels);
    let shader = middle.material.material(MaterialKind::All).unwrap();
    assert_eq!(uniform(shader.uniforms, 280), 0.5); // Key-fill amount.
    // Halfway from identity to a 50% straight red tint, the red row is
    // [0.75, 0, 0, 0.25] in the shader's binary16 coefficient layout.
    let red_row = shader.uniforms[80..88]
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_ne_bytes)
        .collect::<Vec<_>>();
    assert_eq!(red_row, [0x3a00, 0, 0, 0x3400]);
    for (factor, endpoint) in [(-0.5, plain), (1.5, tinted)] {
        let clamped = plain.lerp(&tinted, factor).unwrap();
        let actual = clamped.material.material(MaterialKind::All).unwrap();
        let expected = endpoint.material.material(MaterialKind::All).unwrap();
        assert_eq!(actual.uniforms, expected.uniforms);
        assert_eq!(actual.extension, expected.extension);
    }
}

#[test]
fn material_transition_switches_disabled_refraction_without_generating_nan() {
    let pixels = Size::new(64, 48).unwrap();
    let enabled = clear_recipe().build_for_raster(pixels, 1.0, None).unwrap();
    let disabled = clear_recipe()
        .build_with_layer_effects(
            pixels,
            1.0,
            None,
            LayerEffects {
                refraction_depth: Some(0.0),
                ..LayerEffects::default()
            },
        )
        .unwrap();
    assert!(enabled.lerp(&disabled, f32::NAN).is_err());

    let before = enabled.lerp(&disabled, 0.49).unwrap();
    let at = enabled.lerp(&disabled, 0.5).unwrap();
    let before = before.material.material(MaterialKind::All).unwrap();
    let at = at.material.material(MaterialKind::All).unwrap();
    let enabled = enabled.material.material(MaterialKind::All).unwrap();
    // Zero band height is stored as an infinite reciprocal in the shader.
    for offset in [20, 28] {
        let enabled = uniform(enabled.uniforms, offset);
        assert!(enabled.is_finite() && enabled > 0.0);
        assert_eq!(uniform(before.uniforms, offset), enabled);
        assert_eq!(uniform(at.uniforms, offset), f32::INFINITY);
    }
}
