//! CPU mechanism tests. Only one motor drives the gear pair.
use serde_json::json;
use vcad_ir::{Document, JointKind, Vec3};
use vcad_kernel_physics::PhysicsWorld;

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
                w.step(4. / n as f32);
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
        w.step(0.001);
    }
    near(w.get_joint_states()["crank"].velocity, 0.);
    w.apply_joint_torque("crank", 0.);
    w.step(0.001);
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
    w.step(0.001);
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
    w.step(dt);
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
        w.step(0.001);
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
