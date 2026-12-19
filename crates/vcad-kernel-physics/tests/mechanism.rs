//! CPU mechanism tests. Only one motor drives the gear pair.
use serde_json::json;
use vcad_ir::{Document, JointKind, Vec3};
use vcad_kernel_physics::{JointDynamics, PhysicsError, PhysicsWorld};

fn gears() -> Document {
    let gear = |id, teeth| {
        json!({"id":id, "op":{
            "type":"SpurGear","module":1.5,"teeth":teeth,"pressure_angle_deg":20.0,
            "face_width":6.0,"bore_diameter":6.4,"backlash":0.15
        }})
    };
    let joint = |id, x| {
        json!({
            "id":id,"parentInstanceId":"frame","childInstanceId":id,
            "parentAnchor":{"x":x,"y":35,"z":5.5},"childAnchor":{"x":0,"y":0,"z":0},
            "kind":{"type":"Revolute","axis":{"x":0,"y":0,"z":1}},"state":0
        })
    };
    let mut follower = joint("wheel", 30);
    follower["coupling"] = json!({"driver":"crank","ratio":-0.5,"offset":355.5});
    // The follower's stored state deliberately disagrees with the coupling.
    serde_json::from_value(json!({
        "version":"0.1","nodes":{
            "1":{"id":1,"op":{"type":"Cube","size":{"x":100,"y":70,"z":5}}},
            "2":gear(2,20),"3":gear(3,40)
        },
        "materials":{},"part_materials":{},"roots":[],
        "partDefs":{"f":{"id":"f","root":1},"a":{"id":"a","root":2},"b":{"id":"b","root":3}},
        "instances":[{"id":"frame","partDefId":"f"},{"id":"crank","partDefId":"a"},
                     {"id":"wheel","partDefId":"b"}],
        "joints":[follower, joint("crank",75)],"groundInstanceId":"frame"
    }))
    .unwrap()
}

fn world(doc: &Document) -> PhysicsWorld {
    let mut w = PhysicsWorld::from_document(doc).unwrap();
    w.set_gravity(0., 0., 0.);
    w
}

fn near(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-7, "{actual} vs {expected}");
}

#[test]
fn gear_ratio_phase_and_reversal_at_two_timesteps() {
    for n in [4000, 8000] {
        let mut w = world(&gears());
        near(w.get_joint_states()["wheel"].position, 355.5);
        for speed in [180., -180.] {
            w.set_joint_velocity("crank", speed);
            for _ in 0..n {
                w.try_step(4. / n as f32).unwrap();
            }
            let s = w.get_joint_states();
            near(s["crank"].velocity, speed);
            near(s["wheel"].velocity, -0.5 * speed);
            near(s["wheel"].position, 355.5 - 0.5 * s["crank"].position);
            near(s["wheel"].effort, 0.);
        }
    }
}

#[test]
fn load_reflects_to_the_crank_and_the_wheel_can_backdrive() {
    let mut w = world(&gears());
    // Virtual work: +0.01 Nm at the crank balances +0.02 Nm on the wheel.
    w.apply_joint_torque("crank", 0.01);
    w.apply_joint_torque("wheel", 0.02);
    for _ in 0..100 {
        w.try_step(0.001).unwrap();
    }
    near(w.get_joint_states()["crank"].velocity, 0.);
    w.apply_joint_torque("crank", 0.);
    w.try_step(0.001).unwrap();
    let s = w.get_joint_states();
    assert!(s["crank"].velocity < 0.);
    near(s["wheel"].velocity, -0.5 * s["crank"].velocity);
}

#[test]
fn rack_ratio_is_mm_per_degree_even_when_follower_is_listed_first() {
    let mut doc = gears();
    let js = doc.joints.as_mut().unwrap();
    js[1].state = 12.;
    js[0].kind = JointKind::Slider {
        axis: Vec3::new(1., 0., 0.),
        limits: None,
        effort_limit: None,
        velocity_limit: None,
    };
    js[0].coupling.as_mut().unwrap().offset = 8.;
    let mut w = world(&doc);
    near(w.get_joint_states()["wheel"].position, 2.);
    w.apply_joint_torque("crank", 0.001);
    w.try_step(0.001).unwrap();
    let s = w.get_joint_states();
    assert!(s["crank"].velocity > 0.);
    near(s["wheel"].velocity, -0.5 * s["crank"].velocity);
    near(s["wheel"].position, 8. - 0.5 * s["crank"].position);
}

#[test]
fn acceleration_includes_the_followers_reflected_inertia() {
    let mut w = world(&gears());
    // Sibling joints with fixed centers have no inertial cross term.
    let mass = phyz::rigid::crba(w.model(), w.phyz_state());
    let (_, a, ..) = w.joint_addressing("crank").unwrap();
    let (_, b, ..) = w.joint_addressing("wheel").unwrap();
    let dt = 0.001_f32;
    w.apply_joint_torque("crank", 1e-4);
    w.try_step(dt).unwrap();
    let expected = 1e-4 * f64::from(dt) / (mass[(a, a)] + 0.25 * mass[(b, b)]);
    near(w.get_joint_velocity_raw("crank").unwrap()[0], expected);
}

#[test]
fn train_preserves_both_meshes_under_load_from_last_wheel() {
    let mut doc = gears();
    let instances = doc.instances.as_mut().unwrap();
    let mut third = instances[1].clone();
    third.id = "third".into();
    instances.push(third);
    let js = doc.joints.as_mut().unwrap();
    let mut next = js[0].clone();
    next.id = "third".into();
    next.child_instance_id = "third".into();
    next.parent_anchor.x = -15.;
    next.coupling = Some(vcad_ir::JointCoupling {
        driver: "wheel".into(),
        ratio: -2.,
        offset: 720.,
    });
    js.insert(0, next);
    let mut w = world(&doc);
    near(w.get_joint_states()["third"].position, 9.);
    w.apply_joint_torque("third", 1e-4);
    for _ in 0..100 {
        w.try_step(0.001).unwrap();
    }
    let s = w.get_joint_states();
    assert!(s["crank"].velocity > 0.);
    near(s["wheel"].velocity, -0.5 * s["crank"].velocity);
    near(s["third"].velocity, s["crank"].velocity);
}

#[test]
fn invalid_couplings_are_reported_at_construction() {
    for driver in ["missing", "wheel"] {
        let mut doc = gears();
        doc.joints.as_mut().unwrap()[0]
            .coupling
            .as_mut()
            .unwrap()
            .driver = driver.into();
        assert!(PhysicsWorld::from_document(&doc).is_err());
    }
    let mut doc = gears();
    doc.joints.as_mut().unwrap()[1].kind = JointKind::Fixed;
    assert!(PhysicsWorld::from_document(&doc).is_err());
}

fn gap(w: &PhysicsWorld) -> f64 {
    let s = w.get_joint_states();
    (s["wheel"].position + 0.5 * s["crank"].position - 355.5).to_radians()
}

#[test]
fn singular_inertia_cannot_advance_the_crank_as_a_free_rotor() {
    let mut w = world(&gears());
    w.apply_joint_torque("crank", 0.001);
    w.try_step(0.001).unwrap();
    let before = w.phyz_state().clone();
    let model_dt = w.model().dt;
    w.scale_instance_mass("wheel", 0.);
    w.apply_joint_torque("crank", 0.01);
    let err = w.try_step(0.0005).unwrap_err();
    assert!(matches!(err, PhysicsError::MechanismSolve(_)));
    assert!(err.to_string().contains("singular"));
    assert_eq!(w.model().dt, model_dt);
    let after = w.phyz_state();
    assert_eq!(after.time, before.time);
    assert_eq!(after.q.as_slice(), before.q.as_slice());
    assert_eq!(after.v.as_slice(), before.v.as_slice());
    assert_eq!(after.ctrl.as_slice(), before.ctrl.as_slice());
}

#[test]
fn invalid_steps_leave_the_pair_ready_to_retry() {
    let mut w = world(&gears());
    for dt in [0., -0.001, f32::NAN, f32::INFINITY] {
        assert!(matches!(
            w.try_step(dt),
            Err(PhysicsError::InvalidTimestep(_))
        ));
    }
    w.apply_joint_torque("crank", f64::NAN);
    assert!(matches!(
        w.try_step(0.001),
        Err(PhysicsError::MechanismSolve(_))
    ));
    near(w.get_joint_states()["crank"].velocity, 0.);
    near(w.get_joint_states()["wheel"].position, 355.5);
    w.apply_joint_torque("crank", 0.001);
    w.try_step(0.001).unwrap();
    assert!(w.get_joint_states()["crank"].velocity > 0.);
    near(gap(&w), 0.);
}

#[test]
fn tightening_backlash_cannot_launch_a_stationary_pair() {
    for (dt, steps) in [(0.001, 10), (0.0005, 20)] {
        for direction in [-1., 1.] {
            let mut w = world(&gears());
            let play = |backlash| JointDynamics {
                backlash,
                ..Default::default()
            };
            w.set_joint_dynamics("wheel", play(2.)).unwrap();
            w.set_joint_velocity_raw("crank", &[direction]);
            for _ in 0..steps {
                w.try_step(dt).unwrap();
            }
            w.set_joint_velocity_raw("crank", &[0.]);
            w.set_joint_velocity_raw("wheel", &[0.]);
            let before = gap(&w);
            near(before, direction * 0.005);

            // The follower is ~0.286 degrees off center. Both a rigid mesh
            // and a narrower +/-0.1 degree window would move it instantly.
            for width in [0., 0.2] {
                let result = w.set_joint_dynamics("wheel", play(width));
                w.try_step(dt).unwrap();
                near(w.get_joint_states()["crank"].velocity, 0.);
                near(w.get_joint_states()["wheel"].velocity, 0.);
                near(gap(&w), before);
                assert!(result.is_err());
            }
            // A smaller window that still contains the pose is fine.
            w.set_joint_dynamics("wheel", play(1.)).unwrap();
            w.try_step(dt).unwrap();
            near(gap(&w), before);
            w.set_joint_velocity_raw("crank", &[direction]);
            for _ in 0..steps {
                w.try_step(dt).unwrap();
            }
            near(gap(&w).to_degrees(), direction * 0.5);
        }
    }
}

#[test]
fn backlash_crosses_both_flanks_and_releases_on_reversal() {
    let mut w = world(&gears());
    w.set_joint_dynamics(
        "wheel",
        JointDynamics {
            backlash: 0.02_f64.to_degrees(),
            ..Default::default()
        },
    )
    .unwrap();
    w.set_joint_velocity_raw("crank", &[2.]);
    for _ in 0..5 {
        w.try_step(0.001).unwrap();
    }
    near(gap(&w), 0.005);
    near(w.get_joint_states()["wheel"].velocity, 0.);
    for _ in 0..20 {
        w.try_step(0.001).unwrap();
    }
    near(gap(&w), 0.01);
    assert!(w.get_joint_states()["wheel"].velocity < 0.);
    // Starting on one flank, reversal must traverse the full clearance.
    w.set_joint_velocity_raw("crank", &[-2.]);
    w.set_joint_velocity_raw("wheel", &[0.]);
    for _ in 0..15 {
        w.try_step(0.001).unwrap();
    }
    near(gap(&w), -0.005);
    near(w.get_joint_states()["wheel"].velocity, 0.);
    for _ in 0..10 {
        w.try_step(0.001).unwrap();
    }
    near(gap(&w), -0.01);
    assert!(w.get_joint_states()["wheel"].velocity > 0.);
}

#[test]
fn brake_on_follower_stalls_then_slips_and_stops_without_reversing() {
    let mut w = world(&gears());
    w.set_joint_dynamics(
        "wheel",
        JointDynamics {
            dry_friction: 0.02,
            ..Default::default()
        },
    )
    .unwrap();
    w.apply_joint_torque("crank", 0.009);
    for _ in 0..50 {
        w.try_step(0.001).unwrap();
    }
    near(w.get_joint_states()["crank"].velocity, 0.);
    w.apply_joint_torque("crank", 0.011);
    w.try_step(0.001).unwrap();
    assert!(w.get_joint_states()["crank"].velocity > 0.);
    w.apply_joint_torque("crank", 0.);
    w.try_step(0.001).unwrap();
    near(w.get_joint_states()["crank"].velocity, 0.);
    near(gap(&w), 0.);
    w.scale_joint_friction("wheel", 0.);
    w.apply_joint_torque("crank", -0.009);
    w.try_step(0.001).unwrap();
    assert!(w.get_joint_states()["crank"].velocity < 0.);
}

#[test]
fn stiff_output_spring_reaches_static_balance_and_returns_after_unloading() {
    for dt in [0.001, 0.005] {
        let mut w = world(&gears());
        w.set_joint_dynamics(
            "wheel",
            JointDynamics {
                rest_position: 355.5,
                stiffness: 10.,
                damping: 0.02,
                ..Default::default()
            },
        )
        .unwrap();
        w.apply_joint_torque("crank", 0.01);
        for _ in 0..200 {
            w.try_step(dt).unwrap();
        }
        // k_eff = (1/2)^2 k. A torque of 0.01 Nm produces 0.004 rad.
        near(w.get_joint_states()["crank"].position.to_radians(), 0.004);
        near(gap(&w), 0.);
        w.apply_joint_torque("crank", 0.);
        for _ in 0..200 {
            w.try_step(dt).unwrap();
        }
        near(w.get_joint_states()["crank"].position, 0.);
    }
}

#[test]
fn follower_stop_also_stops_the_crank() {
    let mut doc = gears();
    if let JointKind::Revolute { limits, .. } = &mut doc.joints.as_mut().unwrap()[0].kind {
        *limits = Some((350., 360.));
    }
    let mut w = world(&doc);
    w.set_joint_velocity("crank", 90.);
    for _ in 0..1000 {
        w.try_step(0.001).unwrap();
    }
    let s = w.get_joint_states();
    near(s["wheel"].position, 350.);
    near(s["crank"].position, 11.);
    near(s["crank"].velocity, 0.);
}

#[test]
fn uncoupled_slider_spring_uses_mm_for_rest_and_si_for_force() {
    let mut doc = gears();
    let slider = &mut doc.joints.as_mut().unwrap()[0];
    slider.coupling = None;
    slider.kind = JointKind::Slider {
        axis: Vec3::new(1., 0., 0.),
        limits: None,
        effort_limit: None,
        velocity_limit: None,
    };
    let mut w = world(&doc);
    w.set_joint_dynamics(
        "wheel",
        JointDynamics {
            stiffness: 100.,
            damping: 3.,
            rest_position: 10.,
            ..Default::default()
        },
    )
    .unwrap();
    w.apply_joint_torque("wheel", 1.);
    for _ in 0..2000 {
        w.try_step(0.001).unwrap();
    }
    near(w.get_joint_states()["wheel"].position, 20.);
    near(w.get_joint_states()["crank"].position, 0.);
}

#[test]
fn invalid_or_misplaced_passive_settings_fail() {
    let mut w = world(&gears());
    for p in [
        JointDynamics {
            stiffness: -1.,
            ..Default::default()
        },
        JointDynamics {
            damping: f64::NAN,
            ..Default::default()
        },
        JointDynamics {
            rest_position: f64::INFINITY,
            ..Default::default()
        },
        JointDynamics {
            dry_friction: -1.,
            ..Default::default()
        },
        JointDynamics {
            backlash: 1.,
            ..Default::default()
        },
    ] {
        assert!(w.set_joint_dynamics("crank", p).is_err());
    }
    assert!(w.set_joint_dynamics("missing", Default::default()).is_err());
}

#[test]
fn a_locked_wheel_leaves_only_the_free_play_at_the_crank() {
    let mut doc = gears();
    if let JointKind::Revolute { limits, .. } = &mut doc.joints.as_mut().unwrap()[0].kind {
        *limits = Some((355.5, 355.5));
    }
    let mut w = world(&doc);
    w.set_joint_dynamics(
        "wheel",
        JointDynamics {
            backlash: 2.,
            ..Default::default()
        },
    )
    .unwrap();
    for direction in [1., -1.] {
        w.apply_joint_torque("crank", 0.005 * direction);
        for _ in 0..200 {
            w.try_step(0.0001).unwrap();
        }
        let s = w.get_joint_states();
        near(s["crank"].position, 2. * direction);
        near(s["crank"].velocity, 0.);
        near(s["wheel"].position, 355.5);
    }
}

#[test]
fn finite_brake_slips_on_impact_then_holds_a_static_load() {
    let mut w = world(&gears());
    w.set_joint_dynamics(
        "wheel",
        JointDynamics {
            dry_friction: 0.02,
            backlash: 2.,
            ..Default::default()
        },
    )
    .unwrap();
    // The crank builds up kinetic energy across 2 degrees of free travel.
    // Inelastic engagement retains I1 / (I1 + r² I2) of that energy.
    // The net braking torque then equals the original accelerating torque,
    // so the extra travel is that fraction of the original travel.
    let mass = phyz::rigid::crba(w.model(), w.phyz_state());
    let (_, a, ..) = w.joint_addressing("crank").unwrap();
    let (_, b, ..) = w.joint_addressing("wheel").unwrap();
    let extra = 2. * mass[(a, a)] / (mass[(a, a)] + 0.25 * mass[(b, b)]);
    w.apply_joint_torque("crank", 0.005);
    for _ in 0..10000 {
        w.try_step(0.000001).unwrap();
    }
    let s = w.get_joint_states();
    near(gap(&w).to_degrees(), 1.);
    near(s["crank"].velocity, 0.);
    near(s["wheel"].velocity, 0.);
    let actual = s["crank"].position - 2.;
    assert!(
        (actual - extra).abs() < 0.01 * extra,
        "slip {actual} vs {extra}"
    );
}

#[test]
fn inconsistent_initial_phase_and_stops_are_rejected() {
    let mut doc = gears();
    if let JointKind::Revolute { limits, .. } = &mut doc.joints.as_mut().unwrap()[0].kind {
        *limits = Some((-10., 10.));
    }
    assert!(PhysicsWorld::from_document(&doc).is_err());
}
