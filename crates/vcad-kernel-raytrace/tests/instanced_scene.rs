//! `GpuScene::instanced` — rigid parts traced through a per-instance matrix
//! must render what the baked placement renders.
//!
//! The baked path (`placed` for BRep, `from_mesh_bvh_placed` for meshes) is
//! the reference: it is what `vcad-render --photoreal --gpu` ships. The
//! instanced path moves the ray instead of the surfaces, so the two only
//! differ by f32 rounding, which shows up as a handful of silhouette pixels.
//!
//! ```text
//! cargo test -p vcad-kernel-raytrace --features gpu --test instanced_scene -- --ignored
//! ```

#![cfg(all(feature = "gpu", not(target_arch = "wasm32")))]

use vcad_kernel_gpu::{GpuContext, GpuError};
use vcad_kernel_math::{Dir3, Point3, Transform, Vec3};
use vcad_kernel_primitives::{make_cube, make_cylinder};
use vcad_kernel_raytrace::gpu::{GpuAreaLight, GpuCamera, GpuMaterial, GpuRenderState, GpuScene};
use vcad_kernel_raytrace::{BrepBvh, Bvh};

const W: u32 = 128;
const H: u32 = 128;
/// Facets round the arm cylinder. Fine on purpose: thin triangles are what
/// expose an imprecise hit distance.
const SEGS: u32 = 512;

fn ctx_or_skip(test: &str) -> Option<&'static GpuContext> {
    match pollster::block_on(GpuContext::init()) {
        Ok(ctx) => Some(ctx),
        Err(GpuError::NoAdapter) => {
            eprintln!("[{test}] skipped: no compatible GPU adapter");
            None
        }
        Err(e) => panic!("GPU init failed unexpectedly: {e}"),
    }
}

fn state(frame: u32, debug: u32) -> GpuRenderState {
    let mut s = GpuRenderState::new(frame);
    s.enable_edges = 0;
    s.stylize = 0;
    s.ground_enabled = 0;
    s.debug_mode = debug;
    if let Some(d) = std::env::var("VCAD_DEPTH")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        s.max_depth = d;
    }
    s
}

fn camera() -> GpuCamera {
    GpuCamera::new(
        [60.0, -70.0, 55.0],
        [10.0, 0.0, 10.0],
        [0.0, 0.0, 1.0],
        40.0_f32.to_radians(),
        W,
        H,
    )
}

fn lights() -> Vec<GpuAreaLight> {
    let panel = |c: [f32; 3], e: f32| GpuAreaLight {
        center: [c[0], c[1], c[2], 0.0],
        u: [20.0, 0.0, 0.0, 0.0],
        v: [0.0, -20.0, 0.0, 0.0],
        emission: [e, e, e, 0.0],
    };
    vec![
        panel([10.0, -20.0, 90.0], 2.0),
        panel([-40.0, 30.0, 60.0], 0.6),
    ]
}

/// A "base" cube (BRep, analytic planes) and an "arm" cylinder (tessellated:
/// triangle surfaces, the case `placed` cannot move), the arm swung about a
/// horizontal joint axis through (0, 0, 20).
fn parts() -> (vcad_kernel_primitives::BRepSolid, Bvh) {
    let base = make_cube(20.0, 20.0, 20.0);
    (base, Bvh::build_mesh(&arm_mesh(&Transform::identity())))
}

/// The tessellated arm, laid along +x on the joint, then moved by `pose` —
/// vertex by vertex, here in the test, with no packer involved.
fn arm_mesh(pose: &Transform) -> vcad_kernel_tessellate::TriangleMesh {
    let segs: u32 = std::env::var("VCAD_SEGS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(SEGS);
    let arm = make_cylinder(4.0, 40.0, segs);
    let mut mesh = vcad_kernel_tessellate::tessellate_brep(&arm, segs);
    // Lay the cylinder (axis +z) along +x, then sit its root on the joint.
    let lay =
        pose.then(&Transform::translation(10.0, 10.0, 20.0))
            .then(&Transform::rotation_about_axis(
                &Dir3::new_normalize(Vec3::new(0.0, 1.0, 0.0)),
                std::f64::consts::FRAC_PI_2,
            ));
    for v in mesh.vertices.chunks_mut(3) {
        let p = lay.apply_point(&Point3::new(v[0] as f64, v[1] as f64, v[2] as f64));
        v.copy_from_slice(&[p.x as f32, p.y as f32, p.z as f32]);
    }
    for n in mesh.normals.chunks_mut(3) {
        let d = lay.apply_vec(&Vec3::new(n[0] as f64, n[1] as f64, n[2] as f64));
        n.copy_from_slice(&[d.x as f32, d.y as f32, d.z as f32]);
    }
    if std::env::var("VCAD_FLAT").is_ok() {
        // Flat shading, as an STL bake (no vertex normals) gives.
        mesh.normals.clear();
    }
    mesh
}

fn joint(angle: f64) -> Transform {
    // Rotate about the y-axis line through (10, 10, 20).
    Transform::translation(10.0, 10.0, 20.0)
        .then(&Transform::rotation_about_axis(
            &Dir3::new_normalize(Vec3::new(0.3, 1.0, 0.2)),
            angle,
        ))
        .then(&Transform::translation(-10.0, -10.0, -20.0))
}

fn baked(base: &vcad_kernel_primitives::BRepSolid, arm: &Bvh, pose: &Transform) -> GpuScene {
    let mut s = GpuScene::from_brep(base)
        .unwrap()
        .merge(GpuScene::from_mesh_bvh_placed(arm, GpuMaterial::default(), Some(pose)).unwrap());
    s.lights = lights();
    s
}

fn instanced(base: &vcad_kernel_primitives::BRepSolid, arm: &Bvh) -> GpuScene {
    let mut s = GpuScene::instanced(vec![
        GpuScene::from_brep(base).unwrap(),
        GpuScene::from_mesh_bvh(arm).unwrap(),
    ]);
    s.lights = lights();
    s
}

fn render(ctx: &GpuContext, scene: &GpuScene, st: GpuRenderState) -> Vec<u8> {
    let pipeline = vcad_kernel_raytrace::gpu::brep_pipeline(ctx).expect("pipeline");
    pollster::block_on(pipeline.render_with_render_state(ctx, scene, &camera(), W, H, None, st))
        .expect("render")
        .0
}

/// `VCAD_DUMP=dir` writes each checked frame as a PPM, for looking at.
fn dump(name: &str, rgba: &[u8]) {
    let Ok(dir) = std::env::var("VCAD_DUMP") else {
        return;
    };
    let mut out = format!("P6 {W} {H} 255\n").into_bytes();
    out.extend(rgba.chunks(4).flat_map(|p| [p[0], p[1], p[2]]));
    std::fs::write(format!("{dir}/{name}.ppm"), out).unwrap();
}

fn differing_pixels(a: &[u8], b: &[u8], tol: u8) -> usize {
    a.chunks(4)
        .zip(b.chunks(4))
        .filter(|(p, q)| (0..3).any(|c| p[c].abs_diff(q[c]) > tol))
        .count()
}

/// Normals (debug mode 1) are deterministic: same pixels, same colours, up to
/// rounding on the silhouette. This checks the ray goes into the instance
/// frame *and* the normal comes back out of it.
#[test]
#[ignore = "requires GPU"]
fn instanced_normals_match_the_baked_placement() {
    let Some(ctx) = ctx_or_skip("instanced_normals_match_the_baked_placement") else {
        return;
    };
    let (base, arm) = parts();
    let mut inst = instanced(&base, &arm);
    let mut prev: Option<Vec<u8>> = None;
    for angle in [0.0, 0.6, -1.1, 2.4] {
        let pose = joint(angle);
        inst.set_instance_transform(1, &pose);
        let want = render(ctx, &baked(&base, &arm, &pose), state(1, 1));
        let got = render(ctx, &inst, state(1, 1));
        // Covered = not the background colour (the corner pixel is sky).
        let sky = want[..4].to_vec();
        let lit = want
            .chunks(4)
            .filter(|p| differing_pixels(p, &sky, 2) == 1)
            .count();
        if let Some(prev) = &prev {
            assert!(
                differing_pixels(prev, &got, 6) > 50,
                "the arm did not move on screen between poses",
            );
        }
        prev = Some(got.clone());
        dump(&format!("normals-{angle}"), &got);
        let bad = differing_pixels(&want, &got, 6);
        eprintln!("angle {angle}: {bad} of {lit} covered pixels differ");
        assert!(lit > 500, "nothing on screen at angle {angle}");
        assert!(
            bad * 200 < lit,
            "angle {angle}: instanced and baked normals disagree on {bad} of {lit} pixels",
        );
    }
}

/// Shaded and accumulated to 64 spp, at the identity pose, against the plain
/// unplaced merge: the same picture, byte for byte. (Not at a rotated pose:
/// there `from_mesh_bvh_placed` picks up dark facet stripes along the
/// cylinder that neither the unplaced mesh nor the instanced one has — a
/// pre-existing defect of the baked path, recorded in
/// docs/spikes/2026-12-instance-transforms.md. `VCAD_ANGLE=0.8` shows it.)
#[test]
#[ignore = "requires GPU"]
fn instanced_shading_matches_the_unplaced_merge() {
    let Some(ctx) = ctx_or_skip("instanced_shading_matches_the_unplaced_merge") else {
        return;
    };
    let (base, arm) = parts();
    let angle: f64 = std::env::var("VCAD_ANGLE")
        .ok()
        .and_then(|a| a.parse().ok())
        .unwrap_or(0.0);
    let pose = joint(angle);
    let mut inst = instanced(&base, &arm);
    inst.set_instance_transform(1, &pose);
    let bake = if angle == 0.0 {
        let mut s = GpuScene::from_brep(&base)
            .unwrap()
            .merge(GpuScene::from_mesh_bvh(&arm).unwrap());
        s.lights = lights();
        s
    } else {
        baked(&base, &arm, &pose)
    };

    let pipeline = vcad_kernel_raytrace::gpu::brep_pipeline(ctx).expect("pipeline");
    let cam = camera();
    let mut a = pipeline.resident_scene(ctx, &bake, W, H);
    let mut b = pipeline.resident_scene(ctx, &inst, W, H);
    let (mut pa, mut pb) = (Vec::new(), Vec::new());
    for f in 1..=64u32 {
        pa = pollster::block_on(pipeline.render_resident(ctx, &mut a, &cam, state(f, 0))).unwrap();
        pb = pollster::block_on(pipeline.render_resident(ctx, &mut b, &cam, state(f, 0))).unwrap();
    }
    dump("shaded-baked", &pa);
    dump("shaded-instanced", &pb);
    let bad = differing_pixels(&pa, &pb, 0);
    eprintln!("angle {angle}, 64 spp: {bad} pixels differ");
    if angle == 0.0 {
        assert_eq!(
            bad, 0,
            "instanced identity pose differs from the plain merge"
        );
    }
}

/// Re-posing a resident instanced scene and resetting accumulation must give
/// frame 1 of the new pose, not a blend with the old one; and posing back
/// must give the original frame 1 again, byte for byte.
#[test]
#[ignore = "requires GPU"]
fn reposing_a_resident_instanced_scene_resets_cleanly() {
    let Some(ctx) = ctx_or_skip("reposing_a_resident_instanced_scene_resets_cleanly") else {
        return;
    };
    let (base, arm) = parts();
    let mut inst = instanced(&base, &arm);
    inst.set_instance_transform(1, &joint(0.3));
    let pipeline = vcad_kernel_raytrace::gpu::brep_pipeline(ctx).expect("pipeline");
    let cam = camera();
    let mut res = pipeline.resident_scene(ctx, &inst, W, H);
    let first =
        pollster::block_on(pipeline.render_resident(ctx, &mut res, &cam, state(1, 0))).unwrap();
    for f in 2..=16u32 {
        pollster::block_on(pipeline.render_resident(ctx, &mut res, &cam, state(f, 0))).unwrap();
    }
    inst.set_instance_transform(1, &joint(1.5));
    res.update_scene(ctx, &inst);
    res.reset_accumulation(ctx);
    let moved =
        pollster::block_on(pipeline.render_resident(ctx, &mut res, &cam, state(1, 0))).unwrap();
    assert_ne!(first, moved, "re-posing the arm changed nothing on screen");

    inst.set_instance_transform(1, &joint(0.3));
    res.update_scene(ctx, &inst);
    res.reset_accumulation(ctx);
    let back =
        pollster::block_on(pipeline.render_resident(ctx, &mut res, &cam, state(1, 0))).unwrap();
    assert_eq!(
        first, back,
        "posing back and resetting did not reproduce frame 1"
    );
}

/// Off the identity pose, shaded: the referee is the arm mesh moved vertex
/// by vertex before packing (`arm_mesh(pose)` + `from_mesh_bvh`, no
/// placement anywhere).
///
/// All three — referee, instanced, and the baked `from_mesh_bvh_placed` —
/// must agree, on a finely tessellated cylinder (512 thin facets), which is
/// the case that used to fail.
///
/// **What this caught (2026-12-16).** The referee and the baked render came
/// out darker than the instanced one from the first bounce on, with
/// acne-like speckle that grew with tessellation (mean 0.6/255 at 48
/// segments, 1.6/255 at 512). Cause: Möller-Trumbore's `t` from a far origin
/// is not accurate enough on thin triangles, so the integrator's hit point
/// landed under the facet and bounce rays started inside the part. The
/// instanced arm escaped it only because its vertices were axis-aligned in
/// its own frame. Fixed by `refine_triangle_hit` in `brep.wgsl`; with it the
/// three renders differ by 0.001/255. `VCAD_SEGS`, `VCAD_FLAT`, `VCAD_POSE`
/// and `VCAD_CONTROL` are the knobs that isolated it.
#[test]
#[ignore = "requires GPU"]
fn instanced_shading_matches_a_premoved_mesh_off_identity() {
    let Some(ctx) = ctx_or_skip("instanced_shading_matches_a_premoved_mesh_off_identity") else {
        return;
    };
    let (base, arm) = parts();
    let pose = match std::env::var("VCAD_POSE").as_deref() {
        Ok("trans") => Transform::translation(3.0, -8.0, 5.0),
        Ok("rotz") => Transform::rotation_z(0.8),
        _ => joint(0.8),
    };
    let mut inst = instanced(&base, &arm);
    inst.set_instance_transform(1, &pose);
    let mut premoved = GpuScene::from_brep(&base)
        .unwrap()
        .merge(GpuScene::from_mesh_bvh(&Bvh::build_mesh(&arm_mesh(&pose))).unwrap());
    premoved.lights = lights();
    let bake = baked(&base, &arm, &pose);

    let pipeline = vcad_kernel_raytrace::gpu::brep_pipeline(ctx).expect("pipeline");
    let cam = camera();
    let render64 = |scene: &GpuScene| {
        let mut res = pipeline.resident_scene(ctx, scene, W, H);
        let mut px = Vec::new();
        for f in 1..=64u32 {
            px = pollster::block_on(pipeline.render_resident(ctx, &mut res, &cam, state(f, 0)))
                .unwrap();
        }
        px
    };
    let (r, i, b) = (render64(&premoved), render64(&inst), render64(&bake));
    if std::env::var("VCAD_CONTROL").is_ok() {
        // The pre-moved mesh as an identity instance: instancing machinery
        // with world-frame vertices.
        let mut c = GpuScene::instanced(vec![
            GpuScene::from_brep(&base).unwrap(),
            GpuScene::from_mesh_bvh(&Bvh::build_mesh(&arm_mesh(&pose))).unwrap(),
        ]);
        c.lights = lights();
        let ci = render64(&c);
        eprintln!(
            "control (premoved as identity instance) vs premoved: {}",
            differing_pixels(&r, &ci, 0)
        );
    }
    dump("offid-premoved", &r);
    dump("offid-instanced", &i);
    dump("offid-baked", &b);
    let ri = differing_pixels(&r, &i, 24);
    let rb = differing_pixels(&r, &b, 24);
    eprintln!("64 spp, skewed pose, pixels off by >24/255: instanced {ri}, baked {rb}");
    assert!(
        ri <= 4,
        "instanced differs from the pre-moved mesh on {ri} pixels"
    );
    assert!(
        rb <= 4,
        "baked differs from the pre-moved mesh on {rb} pixels"
    );
}
