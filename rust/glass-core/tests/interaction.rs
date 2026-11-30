use liquid_glass_core::{
    interaction::{Input, Spring, controller::Controller},
    overlay::Fill,
};

#[test]
fn cursor_release_animates_back_to_rest_and_stops_requesting_frames() {
    let mut controller = Controller::new([96.0, 40.0]).unwrap();
    let start = 10.0;
    assert_eq!(controller.fill(), Fill::Idle);
    assert!(controller.sample(start).unwrap().is_none());

    controller.set_hovered(true);
    assert_eq!(controller.fill(), Fill::Rollover);
    let idle = controller.sample(start).unwrap().unwrap();
    assert!(!idle.needs_frame);

    controller.press(Input::Cursor, [20.0, 15.0]).unwrap();
    controller.drag([30.0, 0.0]).unwrap();
    assert_eq!(controller.fill(), Fill::Pressed);
    controller.sample(start).unwrap().unwrap();
    let dragged = controller.sample(start + 0.08).unwrap().unwrap();
    assert!(dragged.scale[0] > dragged.scale[1]);
    assert!(dragged.translation[0] > 0.0);
    assert!(dragged.glow.opacity > 0.0);
    assert!(dragged.needs_frame);

    controller.release();
    assert!(!controller.is_pressed());
    assert_eq!(controller.fill(), Fill::Rollover);
    let mut settling = controller.sample(start + 0.08).unwrap().unwrap();
    assert_eq!(settling.translation, dragged.translation);
    assert!(settling.needs_frame);
    for frame in 6..=180 {
        let time = start + f64::from(frame) / 60.0;
        if let Some(sample) = controller.sample(time).unwrap() {
            settling = sample;
        }
    }
    assert_eq!(settling.scale, [1.0; 2]);
    assert_eq!(settling.translation, [0.0; 2]);
    assert_eq!(settling.glow.opacity, 0.0);
    assert_eq!(settling.glow.big_opacity, 0.0);
    assert!(!controller.needs_frame());
    assert!(controller.sample(start + 4.0).unwrap().is_none());
}

#[test]
fn reduced_motion_keeps_touch_glow_until_highlighting_is_disabled() {
    let mut controller = Controller::new([96.0, 40.0]).unwrap();
    controller.set_hovered(true);
    controller.set_reduced_motion(true);
    controller.press(Input::Touch, [12.0, 16.0]).unwrap();
    controller.set_hovered(true);

    let pressed = controller.sample(0.0).unwrap().unwrap();
    assert_eq!(pressed.scale, [1.0; 2]);
    assert_eq!(pressed.translation, [0.0; 2]);
    assert_eq!(pressed.glow.position, [12.0, 16.0]);
    assert!(pressed.glow.opacity > 0.0);
    assert!(!pressed.needs_frame);

    controller.drag([60.0, -3.0]).unwrap();
    let dragged = controller.sample(0.1).unwrap().unwrap();
    assert_eq!(dragged.scale, [1.0; 2]);
    assert_eq!(dragged.translation, [0.0; 2]);
    assert_eq!(dragged.glow.position, [72.0, 13.0]);
    assert_eq!(dragged.glow.opacity, pressed.glow.opacity * 0.5);
    assert_eq!(dragged.glow.scale, 2.0);

    controller.set_reduced_highlighting(true);
    let reduced = controller.sample(0.2).unwrap().unwrap();
    assert_eq!(reduced.glow.opacity, 0.0);
    assert_eq!(reduced.glow.big_opacity, 0.0);
    assert!(!reduced.needs_frame);
    assert_eq!(controller.fill(), Fill::Pressed);

    controller.release();
    assert_eq!(controller.fill(), Fill::Idle);
    assert!(!controller.sample(0.3).unwrap().unwrap().needs_frame);
}

#[test]
fn rejected_events_preserve_the_gesture_and_cancel_clears_the_presentation() {
    let mut controller = Controller::new([96.0, 40.0]).unwrap();
    controller.set_hovered(true);
    controller.press(Input::Cursor, [20.0, 15.0]).unwrap();
    controller.drag([30.0, 0.0]).unwrap();
    controller.sample(1.0).unwrap();
    controller.sample(1.05).unwrap();
    let mut reference = controller;

    assert!(controller.press(Input::Touch, [f64::NAN, 12.0]).is_err());
    assert!(controller.drag([f64::INFINITY, 0.0]).is_err());
    assert!(controller.resize([0.0, 40.0]).is_err());
    assert!(controller.sample(1.04).is_err());
    assert!(controller.sample(f64::INFINITY).is_err());
    assert_eq!(
        controller.sample(1.10).unwrap(),
        reference.sample(1.10).unwrap()
    );

    controller.cancel();
    assert_eq!(controller.fill(), Fill::Idle);
    assert!(!controller.is_pressed());
    let cancelled = controller.sample(1.10).unwrap().unwrap();
    assert_eq!(cancelled.scale, [1.0; 2]);
    assert_eq!(cancelled.translation, [0.0; 2]);
    assert_eq!(cancelled.glow.opacity, 0.0);
    assert_eq!(cancelled.glow.big_opacity, 0.0);
    assert!(!cancelled.needs_frame);
}

#[test]
fn retargeting_a_spring_keeps_its_momentum() {
    let mut spring = Spring::new(0.0, 0.0).unwrap();
    let response = 0.5;
    let forward = spring.advance(1.0, 0.06, response, 1.0).unwrap().unwrap();
    let after_retarget = spring
        .advance(-1.0, 0.06 + 1.0 / 300.0, response, 1.0)
        .unwrap()
        .unwrap();
    assert!(after_retarget > forward);

    let reversed = spring.advance(-1.0, 0.25, response, 1.0).unwrap().unwrap();
    assert!(reversed < 0.0);
    assert_eq!(spring.advance(-1.0, 0.95, response, 1.0).unwrap(), None);
}
