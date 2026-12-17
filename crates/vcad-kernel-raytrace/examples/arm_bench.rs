//! Spike benchmark (docs/spikes/2026-12-instance-transforms.md): a jointed
//! arm baked to one triangle mesh per rigid link, traced as instances, one
//! joint sweeping while "dragging" and then left still to settle.
//!
//! ```text
//! cargo run --release -p vcad-kernel-raytrace --features gpu --example arm_bench -- DIR [WxH ...]
//! ```
//!
//! DIR holds `<link>.stl` (binary, mm, rest pose, world frame) for every
//! entry of `links.json` (`[{name, parent, axis, origin_mm}]`, parents
//! first). Prints the baked scene's size per slab and, per resolution:
//! re-pose CPU cost, draft (1 spp) frame time, and time to 64 spp still.
//! `ARM_BENCH_OUT=dir` also writes the packed slabs and draft/settled PPMs.

use std::time::{Duration, Instant};

use vcad_kernel_gpu::GpuContext;
use vcad_kernel_math::{Dir3, Transform, Vec3};
#[cfg(feature = "kosm-partial-write")]
use vcad_kernel_raytrace::gpu::INSTANCE_SLAB;
use vcad_kernel_raytrace::gpu::{GpuCamera, GpuGeometry, GpuMaterial, GpuRenderState, GpuScene};
use vcad_kernel_raytrace::{BrepBvh, Bvh};
use vcad_kernel_tessellate::TriangleMesh;

struct Link {
    name: String,
    parent: Option<usize>,
    axis: [f64; 3],
    origin: [f64; 3],
}

fn read_links(dir: &str) -> Vec<Link> {
    // Tiny hand parser: the file is ours and flat.
    let text = std::fs::read_to_string(format!("{dir}/links.json")).expect("links.json");
    let mut links: Vec<Link> = Vec::new();
    for obj in text.split('{').skip(1) {
        let field = |k: &str| -> &str {
            let i = obj
                .find(&format!("\"{k}\""))
                .unwrap_or_else(|| panic!("no {k}"));
            obj[i + k.len() + 3..].trim_start()
        };
        let string = |k: &str| -> Option<String> {
            let v = field(k);
            v.strip_prefix('"')
                .map(|s| s[..s.find('"').unwrap()].to_string())
        };
        let triple = |k: &str| -> Option<[f64; 3]> {
            let v = field(k);
            let v = v.strip_prefix('[')?;
            let nums: Vec<f64> = v[..v.find(']').unwrap()]
                .split(',')
                .map(|s| s.trim().parse().unwrap())
                .collect();
            Some([nums[0], nums[1], nums[2]])
        };
        let name = string("name").unwrap();
        let parent = string("parent").map(|p| links.iter().position(|l| l.name == p).unwrap());
        links.push(Link {
            name,
            parent,
            axis: triple("axis").unwrap_or([0.0, 0.0, 1.0]),
            origin: triple("origin_mm").unwrap(),
        });
    }
    links
}

fn read_stl(path: &str) -> TriangleMesh {
    let b = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let n = u32::from_le_bytes(b[80..84].try_into().unwrap()) as usize;
    assert_eq!(b.len(), 84 + 50 * n, "{path}: not a binary STL");
    let f = |o: usize| f32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let mut vertices = Vec::with_capacity(9 * n);
    for t in 0..n {
        let o = 84 + 50 * t + 12;
        for k in 0..9 {
            vertices.push(f(o + 4 * k));
        }
    }
    TriangleMesh {
        indices: (0..3 * n as u32).collect(),
        vertices,
        normals: Vec::new(),
        face_kinds: Vec::new(),
        face_ids: Vec::new(),
    }
}

/// World placement of every link for joint angles `q` (radians): each joint
/// turns its link about its rest-pose axis through its rest-pose origin.
fn fk(links: &[Link], q: &[f64]) -> Vec<Transform> {
    let mut out: Vec<Transform> = Vec::with_capacity(links.len());
    for (i, l) in links.iter().enumerate() {
        let Some(p) = l.parent else {
            out.push(Transform::identity());
            continue;
        };
        let [ox, oy, oz] = l.origin;
        let axis = Dir3::new_normalize(Vec3::new(l.axis[0], l.axis[1], l.axis[2]));
        let local = Transform::translation(ox, oy, oz)
            .then(&Transform::rotation_about_axis(&axis, q[i]))
            .then(&Transform::translation(-ox, -oy, -oz));
        out.push(out[p].then(&local));
    }
    out
}

fn material(i: usize) -> GpuMaterial {
    let palette = [
        [0.08, 0.08, 0.09],
        [0.80, 0.80, 0.78],
        [0.80, 0.80, 0.78],
        [0.10, 0.10, 0.11],
        [0.80, 0.80, 0.78],
        [0.10, 0.10, 0.11],
        [0.80, 0.80, 0.78],
        [0.35, 0.55, 0.30],
    ];
    let c = palette[i % palette.len()];
    GpuMaterial {
        color: [c[0], c[1], c[2], 1.0],
        roughness: 0.45,
        ..GpuMaterial::default()
    }
}

fn state(frame: u32) -> GpuRenderState {
    let mut s = GpuRenderState::new(frame);
    s.enable_edges = 0;
    s.stylize = 0;
    // Knobs for finding where the frame goes (unset = the renderer's defaults).
    if let Some(d) = std::env::var("ARM_BENCH_DEPTH")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        s.max_depth = d;
    }
    if std::env::var("ARM_BENCH_NO_GROUND").is_ok() {
        s.ground_enabled = 0;
    }
    s
}

fn wait(ctx: &GpuContext) {
    let _ = ctx.device.poll(wgpu::PollType::wait_indefinitely());
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn write_ppm(path: &str, w: u32, h: u32, rgba: &[u8]) {
    let mut out = format!("P6 {w} {h} 255\n").into_bytes();
    out.extend(rgba.chunks(4).flat_map(|p| [p[0], p[1], p[2]]));
    std::fs::write(path, out).unwrap();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = args
        .first()
        .expect("usage: arm_bench DIR [WxH ...]")
        .clone();
    let sizes: Vec<(u32, u32)> = if args.len() > 1 {
        args[1..]
            .iter()
            .map(|s| {
                let (w, h) = s.split_once('x').unwrap();
                (w.parse().unwrap(), h.parse().unwrap())
            })
            .collect()
    } else {
        vec![(400, 300), (600, 450), (800, 600)]
    };
    let out_dir = std::env::var("ARM_BENCH_OUT").ok();
    // The old way: rewrite every slab per pose, for comparison.
    // (Always the case without the `kosm-partial-write` feature.)
    let full_upload =
        std::env::var("ARM_BENCH_FULL_UPLOAD").is_ok() || !cfg!(feature = "kosm-partial-write");
    println!(
        "pose upload: {}",
        if full_upload {
            "every slab (update_scene)"
        } else {
            "instance records only"
        }
    );

    // ---- bake: one BLAS per link ------------------------------------------
    let links = read_links(&dir);
    let t0 = Instant::now();
    let mut tris = 0usize;
    let mut bvhs = Vec::new();
    for l in &links {
        let mesh = read_stl(&format!("{dir}/{}.stl", l.name));
        tris += mesh.indices.len() / 3;
        bvhs.push(Bvh::build_mesh(&mesh));
    }
    let parts: Vec<GpuScene> = bvhs
        .iter()
        .enumerate()
        .map(|(i, b)| GpuScene::from_mesh_bvh_placed(b, material(i), None).unwrap())
        .collect();
    let mut scene = GpuScene::instanced(parts);
    if std::env::var("ARM_BENCH_NO_LIGHTS").is_ok() {
        scene.lights.clear();
    }
    println!("lights: {}", scene.lights.len());
    println!(
        "bake: {} links, {} triangles, BVH build + pack {:.0} ms (offline step)",
        links.len(),
        tris,
        ms(t0.elapsed())
    );
    let mut total = 0usize;
    for slab in scene.slabs() {
        println!("  slab {:<18} {:>10} bytes", slab.label, slab.bytes.len());
        total += slab.bytes.len();
        if let Some(o) = &out_dir {
            std::fs::write(
                format!("{o}/slab-{}.bin", slab.label.replace(' ', "_")),
                slab.bytes,
            )
            .unwrap();
        }
    }
    let mat_bytes = std::mem::size_of_val(scene.materials.as_slice());
    println!(
        "  materials {mat_bytes} bytes; total geometry {total} bytes ({:.1} MB)",
        total as f64 / 1e6
    );
    println!(
        "  per-frame pose upload (instance records only): {} bytes",
        scene.instance_record_bytes()
    );

    // Frame the rest pose from a 3/4 view.
    let (lo, hi) = (scene.bvh_nodes[0].aabb_min, scene.bvh_nodes[0].aabb_max);
    let c = [
        (lo[0] + hi[0]) / 2.0,
        (lo[1] + hi[1]) / 2.0,
        (lo[2] + hi[2]) / 2.0,
    ];
    let r =
        ((hi[0] - lo[0]).powi(2) + (hi[1] - lo[1]).powi(2) + (hi[2] - lo[2]).powi(2)).sqrt() / 2.0;
    println!("  bounds {lo:?} .. {hi:?} (radius {r:.0} mm)");
    let eye = [c[0] + 1.6 * r, c[1] - 2.0 * r, c[2] + 1.2 * r];

    // A desk pose, and the joint we drag (J2, shoulder pitch).
    let mut q = vec![0.0; links.len()];
    let deg = |d: f64| d.to_radians();
    for (i, l) in links.iter().enumerate() {
        q[i] = match l.name.as_str() {
            "turret" => deg(-25.0),
            "upper" => deg(-50.0),
            "upperd" => deg(20.0),
            "fore" => deg(100.0),
            "wrist" => deg(-45.0),
            _ => 0.0,
        };
    }
    let drag = links
        .iter()
        .position(|l| l.name == "upper")
        .unwrap_or(links.len() - 1);

    // ---- re-pose cost on the CPU ------------------------------------------
    let reps = 200;
    let t = Instant::now();
    for k in 0..reps {
        let mut qq = q.clone();
        qq[drag] += 0.01 * k as f64;
        for (i, x) in fk(&links, &qq).iter().enumerate() {
            scene.set_instance_transform(i, x);
        }
    }
    println!(
        "repose (FK + {} instance records), CPU: {:.3} ms",
        links.len(),
        ms(t.elapsed()) / reps as f64
    );
    // The baseline this replaces: re-bake every moved link's triangles.
    let t = Instant::now();
    let poses = fk(&links, &q);
    let baked: Vec<GpuScene> = bvhs
        .iter()
        .zip(&poses)
        .enumerate()
        .map(|(i, (b, p))| GpuScene::from_mesh_bvh_placed(b, material(i), Some(p)).unwrap())
        .collect();
    let merged = GpuScene::merge_all(baked).unwrap();
    println!(
        "repose by re-baking (from_mesh_bvh_placed + merge_all), CPU: {:.1} ms, {} bytes to re-upload",
        ms(t.elapsed()),
        merged.slabs().iter().map(|s| s.bytes.len()).sum::<usize>()
    );

    // ---- GPU ----------------------------------------------------------------
    let ctx = pollster::block_on(GpuContext::init()).expect("GPU");
    println!("device: {:?}", ctx.device.adapter_info());
    let pipeline = vcad_kernel_raytrace::gpu::brep_pipeline(ctx).expect("pipeline");

    for &(w, h) in &sizes {
        let cam = GpuCamera::new(eye, c, [0.0, 0.0, 1.0], 35f32.to_radians(), w, h);
        let mut res = pipeline.resident_scene(ctx, &scene, w, h);
        let tex = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("bench target"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        });
        let view = tex.create_view(&Default::default());
        // Warm up: pipeline caches, first-touch allocations.
        for f in 1..=8 {
            pipeline.render_resident_into(ctx, &mut res, &cam, state(f), &view);
        }
        wait(ctx);

        // Dragging: every frame re-poses, uploads, resets, traces 1 spp.
        let mut upload = Vec::new();
        let mut frame = Vec::new();
        for k in 0..60 {
            let t = Instant::now();
            let mut qq = q.clone();
            qq[drag] += 0.02 * (k as f64 * 0.2).sin();
            for (i, x) in fk(&links, &qq).iter().enumerate() {
                scene.set_instance_transform(i, x);
            }
            #[cfg(feature = "kosm-partial-write")]
            if full_upload {
                res.update_scene(ctx, &scene);
            } else {
                res.write_geometry(ctx, INSTANCE_SLAB, 0, scene.instance_records())
                    .expect("pose write");
            }
            #[cfg(not(feature = "kosm-partial-write"))]
            res.update_scene(ctx, &scene);
            res.reset_accumulation(ctx);
            wait(ctx);
            upload.push(ms(t.elapsed()));
            let t = Instant::now();
            pipeline.render_resident_into(ctx, &mut res, &cam, state(1), &view);
            wait(ctx);
            frame.push(ms(t.elapsed()));
        }
        let draft_img =
            pollster::block_on(pipeline.render_resident(ctx, &mut res, &cam, state(1))).unwrap();

        // Still: accumulate to 64 spp from a fresh reset.
        res.reset_accumulation(ctx);
        wait(ctx);
        let t = Instant::now();
        let mut per = Vec::new();
        for f in 1..=64u32 {
            let tf = Instant::now();
            pipeline.render_resident_into(ctx, &mut res, &cam, state(f), &view);
            wait(ctx);
            per.push(ms(tf.elapsed()));
        }
        let settle_waited = ms(t.elapsed());
        res.reset_accumulation(ctx);
        wait(ctx);
        let t = Instant::now();
        for f in 1..=64u32 {
            pipeline.render_resident_into(ctx, &mut res, &cam, state(f), &view);
        }
        wait(ctx);
        let settle_batched = ms(t.elapsed());
        let settled_img =
            pollster::block_on(pipeline.render_resident(ctx, &mut res, &cam, state(65))).unwrap();

        let px = (w * h) as f64;
        let fm = median(frame.clone());
        println!(
            "{w}x{h} ({:.0}k px): draft 1 spp frame median {fm:.2} ms (p90 {:.2}), \
             pose upload+reset {:.2} ms; 64 spp: {settle_waited:.0} ms waited per frame \
             (median spp {:.2} ms), {settle_batched:.0} ms batched; {:.0} Mpaths/s",
            px / 1e3,
            {
                let mut s = frame.clone();
                s.sort_by(|a, b| a.partial_cmp(b).unwrap());
                s[s.len() * 9 / 10]
            },
            median(upload),
            median(per),
            px * 64.0 / (settle_batched / 1e3) / 1e6,
        );
        if let Some(o) = &out_dir {
            write_ppm(&format!("{o}/draft-{w}x{h}.ppm"), w, h, &draft_img);
            write_ppm(&format!("{o}/settled-{w}x{h}.ppm"), w, h, &settled_img);
        }
    }
}
