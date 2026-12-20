//! Frictionless contact between selected parts on the CPU path.
use serde_json::{json, Value};
use vcad_ir::Document;
use vcad_kernel_physics::{ContactPair, PhysicsWorld};

fn xyz(x: f64, y: f64, z: f64) -> Value {
    json!({"x":x,"y":y,"z":z})
}

fn sliders() -> Value {
    let mass = json!({"mass":1.,"com":xyz(0.,0.,0.),"inertia":[0.00001,0.00001,0.00001,0.,0.,0.]});
    let joint = |id, x| {
        json!({"id":id,"parentInstanceId":"base","childInstanceId":id,
        "parentAnchor":xyz(x,0.,0.),"childAnchor":xyz(0.,0.,0.),
        "kind":{"type":"Slider","axis":xyz(1.,0.,0.)},"state":0.})
    };
    json!({"version":"0.1","materials":{},"part_materials":{},"roots":[],
        "nodes":{"1":{"id":1,"op":{"type":"Sphere","radius":5.0,"segments":24}},
            "2":{"id":2,"op":{"type":"Translate","offset":xyz(-5.,-10.,-10.),"child":3}},
            "3":{"id":3,"op":{"type":"Cube","size":xyz(10.,20.,20.)}}},
        "partDefs":{"s":{"id":"s","root":1,"inertial":mass},"w":{"id":"w","root":2,"inertial":mass}},
        "instances":[{"id":"base","partDefId":"w"},{"id":"a","partDefId":"s"},
            {"id":"b","partDefId":"s"},{"id":"c","partDefId":"s"}],
        "groundInstanceId":"base","joints":[joint("a",0.),joint("b",11.),joint("c",22.)]})
}
fn pair(a: &str, b: &str, e: f64) -> ContactPair {
    ContactPair {
        a: a.into(),
        b: b.into(),
        restitution: e,
        rest_speed: 0.,
    }
}
fn doc(v: &Value) -> Document {
    serde_json::from_value(v.clone()).unwrap()
}
fn world(v: &Value, pairs: &[ContactPair]) -> PhysicsWorld {
    let mut w = PhysicsWorld::from_document_with_contacts(&doc(v), pairs).unwrap();
    w.set_gravity(0., 0., 0.);
    w
}
fn near(got: f64, want: f64) {
    assert!((got - want).abs() < 1e-8, "{got} vs {want}");
}

#[test]
fn two_equal_masses_exchange_velocity_and_resume_travel_in_the_same_step() {
    let mut w = world(&sliders(), &[pair("a", "b", 1.)]);
    w.set_joint_velocity_raw("a", &[1.]);
    let dt = 0.002_f32;
    w.try_step(dt).unwrap();
    let s = w.get_joint_states();
    near(s["a"].position, 1.);
    near(s["b"].position, 1000. * f64::from(dt) - 1.);
    near(s["a"].velocity, 0.);
    near(s["b"].velocity, 1000.);
    let events = w.pair_impulses();
    assert_eq!(events.len(), 1);
    near(events[0].normal_impulse, 1.);
    near(events[0].time_in_step, 0.001);
    near(events[0].approach_speed, 1.);
    near(w.phyz_state().time, f64::from(dt));
    assert!(!w.get_instance_contact("a").unwrap().in_contact);
    w.try_step(dt).unwrap();
    assert!(w.pair_impulses().is_empty());
}

#[test]
fn sequential_impacts_use_the_exit_speed_and_remaining_time() {
    let mut w = world(&sliders(), &[pair("c", "b", 1.), pair("a", "b", 1.)]);
    w.set_joint_velocity_raw("a", &[1.]);
    w.try_step(0.003).unwrap();
    let s = w.get_joint_states();
    for id in ["a", "b"] {
        near(s[id].position, 1.);
        near(s[id].velocity, 0.);
    }
    near(s["c"].velocity, 1000.);
    assert_eq!(w.pair_impulses().len(), 2);
    let first = w.pair_impulses()[0];
    let last = w.pair_impulses()[1];
    assert_eq!((first.pair, last.pair), (1, 0));
    near(first.time_in_step, 0.001);
    near(last.time_in_step, 0.002);
}

#[test]
fn simultaneous_inelastic_contacts_share_momentum() {
    let mut w = world(&sliders(), &[pair("a", "b", 0.), pair("c", "b", 0.)]);
    w.set_joint_velocity_raw("a", &[1.]);
    w.set_joint_velocity_raw("c", &[-1.]);
    w.try_step(0.002).unwrap();
    for j in w.get_joint_states().values() {
        near(j.velocity, 0.);
    }
    assert_eq!(w.pair_impulses().len(), 2);
    for e in w.pair_impulses() {
        near(e.normal_impulse, 1.);
    }
}

#[test]
fn translated_box_rebounds_in_either_order_and_only_inside_its_finite_face() {
    let mut d = sliders();
    d["instances"][2]["partDefId"] = json!("w");
    d["joints"][1]["kind"] = json!({"type":"Fixed"});
    for p in [pair("a", "b", 0.5), pair("b", "a", 0.5)] {
        let mut w = world(&d, &[p]);
        w.set_joint_velocity_raw("a", &[1.]);
        let dt = 0.002_f32;
        w.try_step(dt).unwrap();
        near(w.get_joint_states()["a"].velocity, -500.);
        near(
            w.get_joint_states()["a"].position,
            1. - 0.5 * (1000. * f64::from(dt) - 1.),
        );
        near(w.pair_impulses()[0].normal_impulse, 1.5);
    }
    d["joints"][1]["parentAnchor"] = xyz(11., 25., 0.);
    let mut w = world(&d, &[pair("a", "b", 1.)]);
    w.set_joint_velocity_raw("a", &[1.]);
    w.try_step(0.002).unwrap();
    assert!(w.pair_impulses().is_empty());
    near(w.get_joint_states()["a"].velocity, 1000.);
}

#[test]
fn cylinders_only_interact_inside_their_axial_span() {
    let mut d = sliders();
    d["nodes"]["1"]["op"] = json!({"type":"Cylinder","radius":5.0,"height":6.,"segments":32});
    for (z, expected) in [(2., 1), (9., 0)] {
        d["joints"][1]["parentAnchor"] = xyz(11., 0., z);
        let mut w = world(&d, &[pair("a", "b", 0.)]);
        w.set_joint_velocity_raw("a", &[1.]);
        w.try_step(0.002).unwrap();
        assert_eq!(w.pair_impulses().len(), expected);
        if expected == 1 {
            near(w.get_joint_states()["a"].velocity, 500.);
        }
    }
}

#[test]
fn a_contact_load_reflects_through_a_coupling() {
    let mut d = sliders();
    d["joints"][1]["kind"] = json!({"type":"Fixed"});
    d["joints"][0]["coupling"] = json!({"driver":"c","ratio":-2.0,"offset":0.0});
    let mut w = world(&d, &[pair("a", "b", 0.)]);
    w.set_joint_velocity_raw("a", &[1.]);
    w.set_joint_velocity_raw("c", &[-0.5]);
    w.try_step(0.002).unwrap();
    let s = w.get_joint_states();
    near(s["a"].velocity, 0.);
    near(s["c"].velocity, 0.);
    near(s["c"].position, -0.5);
    near(w.pair_impulses()[0].normal_impulse, 1.25);
}

#[test]
fn the_default_path_does_not_activate_contacts() {
    let mut w = world(&sliders(), &[]);
    w.set_joint_velocity_raw("a", &[1.]);
    w.try_step(0.002).unwrap();
    assert!(w.pair_impulses().is_empty());
    near(w.get_joint_states()["a"].velocity, 1000.);
}

#[test]
fn invalid_pairs_fail_before_stepping() {
    let d = doc(&sliders());
    for pairs in [
        vec![pair("a", "a", 0.)],
        vec![pair("a", "unknown", 0.)],
        vec![pair("a", "b", f64::NAN)],
        vec![pair("a", "b", -0.1)],
        vec![pair("a", "b", 1.01)],
        vec![pair("a", "b", 0.), pair("b", "a", 0.)],
        vec![ContactPair {
            rest_speed: -0.1,
            ..pair("a", "b", 0.)
        }],
        vec![pair("base", "a", 0.)],
    ] {
        assert!(PhysicsWorld::from_document_with_contacts(&d, &pairs).is_err());
    }
}

#[test]
fn grazing_pass_does_not_bounce_off_a_tangent_plane() {
    let mut d = sliders();
    d["joints"][1]["parentAnchor"] = xyz(11., 10.1, 0.);
    let mut w = world(&d, &[pair("a", "b", 1.)]);
    w.set_joint_velocity_raw("a", &[1.]);
    w.try_step(0.022).unwrap();
    assert!(w.pair_impulses().is_empty());
    near(w.get_joint_states()["a"].velocity, 1000.);
    near(
        w.get_joint_states()["a"].position,
        1000. * f64::from(0.022_f32),
    );
}

#[test]
fn a_fixed_child_transfers_load_to_its_moving_parent() {
    let mut d = sliders();
    d["joints"][1]["parentInstanceId"] = json!("a");
    d["joints"][1]["kind"] = json!({"type":"Fixed"});
    let mut w = world(&d, &[pair("c", "b", 0.)]);
    w.set_joint_velocity_raw("a", &[1.]);
    w.try_step(0.002).unwrap();
    let s = w.get_joint_states();
    near(s["a"].velocity, 2000. / 3.);
    near(s["c"].velocity, 2000. / 3.);
    near(w.pair_impulses()[0].normal_impulse, 2. / 3.);
}

#[test]
fn zero_speed_ramp_and_sustained_load_do_not_create_repeated_bounces() {
    let mut d = sliders();
    d["joints"][1]["parentAnchor"] = xyz(10., 0., 0.);
    d["joints"][1]["kind"] = json!({"type":"Fixed"});
    let mut w = world(
        &d,
        &[ContactPair {
            rest_speed: 0.01,
            ..pair("a", "b", 1.)
        }],
    );
    w.set_joint_velocity_raw("a", &[0.002]);
    w.try_step(0.001).unwrap();
    near(w.get_joint_states()["a"].velocity, 0.);
    for _ in 0..40 {
        w.apply_joint_torque("a", 1.);
        w.try_step(0.001).unwrap();
        near(w.get_joint_states()["a"].velocity, 0.);
        near(w.pair_impulses()[0].normal_impulse, 0.001);
    }
    w.apply_joint_torque("a", -1.);
    w.try_step(0.001).unwrap();
    assert!(w.pair_impulses().is_empty());
    assert!(w.get_joint_states()["a"].velocity < 0.);
}

#[test]
fn excessive_overlap_rolls_back_state_time_and_readings() {
    let mut w = world(&sliders(), &[pair("a", "b", 0.)]);
    w.set_joint_velocity_raw("a", &[1.]);
    w.try_step(0.002).unwrap();
    let events = w.pair_impulses().to_vec();
    assert_eq!(events.len(), 1);
    let mut bad = w.phyz_state().clone();
    let (q, ..) = w.joint_addressing("a").unwrap();
    bad.q[q] += 0.0001;
    w.load_phyz_state(&bad).unwrap();
    assert!(w.try_step(0.001).is_err());
    assert_eq!(w.phyz_state().q.as_slice(), bad.q.as_slice());
    assert_eq!(w.phyz_state().v.as_slice(), bad.v.as_slice());
    assert_eq!(w.phyz_state().time, bad.time);
    assert_eq!(w.pair_impulses(), events);
}

#[test]
fn an_impact_cannot_spend_the_dry_friction_budget_twice() {
    let mut d = sliders();
    d["joints"][0]["dynamics"] = json!({"dryFriction":1.});
    let mut w = world(&d, &[pair("a", "b", 0.)]);
    w.set_joint_velocity_raw("a", &[1.]);
    let dt = 0.002_f32;
    w.try_step(dt).unwrap();
    let s = w.get_joint_states();
    near(
        s["a"].velocity + s["b"].velocity,
        1000. * (1. - f64::from(dt)),
    );
}
