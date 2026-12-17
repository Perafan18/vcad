# Spike: instance transforms and a phone budget for the WebGPU path tracer

2026-12-16. A time-boxed spike for the Muni shop configurator
(`muni-shop/docs/plans/2026-12-16-configurator-design.md`), rungs 3 and 4:
live 3D of a Lymb arm in vcad's own WebGPU path tracer, with joints that
sweep. These findings are about the renderer only. Nothing in the shop was
built or measured.

## Answers

| Question | Answer |
|---|---|
| 1. Can the tracer render rigid parts that move every frame without a BVH rebuild? | **Small, and now prototyped.** The one discrepancy it turned up (speckle under skewed rotations) was a hit-distance bug in the existing triangle path, now fixed (§1 Evidence). Instance support needed about 70 lines of WGSL and 200 lines of Rust (plus a 270-line test), all inside `vcad-kernel-raytrace`. kosm-render needs no change for correctness. The one small API a fast per-frame upload needs, `ResidentScene::write_geometry`, is written and tested on a kosm branch (§1 Follow-ups). |
| 2. Frame time on a Lymb-sized scene | M4 Max (native Metal through wgpu): a **1 spp draft takes 14 ms at 400×300 and 32 ms at 600×450**. Settling to **64 spp takes 1.0 s at 400×300 and 2.1 s at 600×450**. **Phone: not measured.** A core-count ratio suggests about 7× slower. The cost is in the integrator, not in the geometry. |
| Baked scene size | 197k triangles across 8 links. **19.2 MB in GPU memory, 2.1 MB brotli on the wire** with the compact triangle record (it was 50.8 MB / 3.6 MB on the BRep layout). The tracer runtime adds about **260 KB brotli** of wasm with no kernel. |

## 1. Instance transforms

### What existed

- **CPU:** `src/tlas.rs` (backed by `kosm_render::Tlas`) already has a real two-level structure with shared BLASes.
- **GPU:** this path had no instancing. `brep.wgsl::trace_bvh` walks one flat BVH in world space.
- **Moving parts today: bake them.**
  - `GpuScene::placed` moves packed analytic surfaces.
  - `GpuScene::from_mesh_bvh_placed` moves triangles at pack time.
  - `merge_all` unions the results.
  - `ResidentScene::update_scene` (kosm-render) re-uploads everything.
- **Problems with baking a moving arm:**
  - Re-baking the arm costs **17.8 ms of CPU** and a **50.8 MB re-upload** per frame (measured).
  - It needs the Rust packers at runtime, which means the kernel crates.
  - Read from the code, not run: `GpuScene::placed` silently skips triangle surfaces, because `SURFACE_SLOTS` has no entry for type 7. Yet it moves their face and node AABBs, so on a mesh scene it would cull wrongly. The configurator's parts are meshes.

### What the prototype adds (commit on this branch)

| File | Change |
|---|---|
| `crates/vcad-kernel-raytrace/src/gpu/instanced.rs` (new) | `GpuScene::instanced(parts)` packs each part as its own BLAS (child indices made absolute). `set_instance_transform(i, &Transform)` re-poses one part. |
| `crates/vcad-kernel-raytrace/src/gpu/shaders/brep.wgsl` | `trace_bvh` → `trace_bvh_from(root, o, d, t_max)`. `trace_scene` dispatches to `trace_instanced` when node 0 is an instance header. `hit_normal` and `hit_tangent` rotate back to world. |
| `crates/vcad-kernel-raytrace/src/gpu/{mod,buffers}.rs` | Module wiring. `studio_lights_for_bvh` becomes `pub(super)`. |
| `crates/vcad-kernel-raytrace/tests/instanced_scene.rs` (new) | Three GPU tests (below). |
| `crates/vcad-kernel-raytrace/examples/arm_bench.rs` (new) | The question 2 benchmark. |

Design points that keep it small:

- **No sixth storage binding.**
  - kosm-render gives a geometry module bindings 1..=5 and this crate already uses all five. Browsers guarantee only 10 storage buffers per stage, and the renderer takes the other five.
  - So the instance records ride at the **front of the BVH-node slab** in node-shaped 48-byte records:
    - one header record;
    - per instance, a world AABB plus the BLAS root;
    - per instance, the world→local 3×4 matrix, bit-cast into the node's fields.
  - A non-instanced scene's node 0 is a real root with `is_leaf` 0 or 1, so the old path is unchanged.
- **`RayHit` is untouched.**
  - That struct belongs to kosm-render.
  - Each face stores its instance index in `GpuFace::_pad2[0]` (a mesh triangle in `GpuTriangle::instance`), which `hit_normal` uses to find the rotation.
  - This only works while instances don't share a BLAS. That is true for an arm, where every link is unique.
  - True BLAS sharing (100 identical bolts) would need an instance id in `RayHit`, which is a kosm-render change.
- **The ray is transformed, not renormalised**, so `t` keeps the same meaning in every frame. No per-hit correction is needed.
- **Instances are looped over linearly, with no top-level BVH.** Eight links means eight AABB tests per ray. A TLAS only pays off at hundreds of instances.
- **Rigid transforms only.** Normals go back through the transpose.

**Per-frame cost of a re-pose:** FK plus 8 records takes **1 µs of CPU**, and the bytes that change are **816 bytes** (1 + 2×8 nodes × 48 B).

### Evidence

`cargo test -p vcad-kernel-raytrace --features gpu --test instanced_scene -- --ignored`, all four pass on the M4 Max:

- **`instanced_normals_match_the_baked_placement`.** A BRep cube plus a tessellated cylinder, swung about a skewed joint axis to four angles. The normals view (debug mode 1) matches the baked placement on **0 of ~16k pixels** at every angle. The test also asserts that the arm moved on screen.
- **`instanced_shading_matches_the_unplaced_merge`.** At the identity pose, 64 spp shaded, the output is **byte-identical** to a plain `merge` of the same parts.
- **`instanced_shading_matches_a_premoved_mesh_off_identity`.** 64 spp at the skewed pose, against a referee that is the mesh with its vertices moved before packing (no placement code involved):
  - A translation or a z rotation matches the referee exactly.
  - At the skewed pose this test first failed: the referee and the baked `from_mesh_bvh_placed` render came out darker than the instanced one from the first bounce on (mean 0.6/255 at 48 segments, 1.6/255 at 512), with acne-like speckle on the arm. The image below is that failure.
  - **Root cause: the hit distance, not the vertices.** Möller-Trumbore's `t` from an origin a metre away is not accurate enough on thin triangles. The integrator's `origin + dir * t` landed under the facet, and the bounce ray it spawned there started inside the part. The instanced arm escaped only because its vertices were axis-aligned in its own frame, where the cancellation happens to be exact.
  - **Fixed** by `refine_triangle_hit` in `brep.wgsl`: slide the origin to the first answer and intersect the facet's plane again, so the leftover error is the size of the correction and not of the ray. All three renders now agree to 0.001/255 at 512 segments, and the test asserts that, at 512.
  - This was live in `vcad-render --photoreal --gpu` for any rotated mesh part; it is a fix to shipping output, not only to the spike.
- **`reposing_a_resident_instanced_scene_resets_cleanly`.** Steps: accumulate 16 frames, re-pose, `reset_accumulation`. The result is a new frame 1. Posing back reproduces the original frame 1 byte for byte, which is the "settle when still" contract.

![before the fix: world-space rotated vertices (left, speckled) vs instanced (right), 512 flat segments, 64 spp](2026-12-instance-transforms/rotated-512seg-world-vs-instanced.png)

The arm itself renders posed through the instance path. The images are the desk pose at 600×450:

| draft, 1 spp | settled, 64 spp |
|---|---|
| ![draft](2026-12-instance-transforms/draft-1spp-600x450.jpg) | ![settled](2026-12-instance-transforms/settled-64spp-600x450.jpg) |

**Pre-existing test failures on main:** `gpu_history` (3), `gpu_reprojection` (2) and `retro_ring_mm` (1) fail on this Mac with or without this change. They were checked against the unmodified `brep.wgsl`.

### Follow-ups done after the spike

1. **Partial geometry write in kosm-render.** `ResidentScene::write_geometry(ctx, slab, offset, bytes)`, with a test that a partial write renders the same as a full `update_scene` and that out-of-range, overrunning and unaligned writes are refused.
   - Commit `b704f9f` on branch `claude/instance-partial-write` of `muni-works/kosm` (local worktree `~/Developer/kosm-instance-write`). **Not pushed**, so vcad's pinned rev does not have it yet.
   - `arm_bench` uses it behind the `kosm-partial-write` feature. A pose is 816 bytes instead of every slab: **about 0.5 ms** for upload + reset against 12 ms the old way on the same loaded machine (5.4–6.1 ms on a quiet one).
   - To turn it on for real: push the kosm branch, bump the rev in the workspace `[patch.crates-io]`, delete the feature.
2. **Triangle hit refinement.** See Evidence above.
3. **Compact triangle record.** See "Baked scene size".

### What is still needed (not built)

1. **Reprojection.** The history and reprojection path reprojects by camera only. While a joint moves, the accumulation must be reset, which is what the prototype does. Moving parts would ghost under temporal reuse. Per-instance motion vectors would be the fix, if a draft stream with history is wanted.
2. **Smooth normals.** The STL bake carries none, so the parts shade faceted. Baking from GLB or the tessellator's own normals fixes that at zero runtime cost.

## 2. Phone budget

### Scene

- **Source:** the lymb v10.8 arm from `~/Developer/rose/arm` (`rose_fork.py` + `skin_v10.py`, `ROSE_ARM=v10`).
- **Links:** split at q = 0 into 8 rigid links: base, turret, upper, upperd, fore, yoke, wrist and tool. That is base + 7, of which the yoke is bolted (J5 is fixed in v10). Skin shells are included; the internal cable is left out.
- **Pipeline:** `docs/spikes/2026-12-instance-transforms/split_links.py` writes one `.loon` per link plus `links.json` (the FK table). Then `vcad export <link>.loon <link>.stl` with the default tessellation, then `arm_bench`.
- **Result:** 197,455 triangles, one material per link.
- **Pose:** the desk pose (J1 −25°, J2 −50°, J3 20°, J4 100°, J6 −45°). The "drag" sweeps J2 every frame.

### Measured: Apple M4 Max, native wgpu on Metal

Measured with `cargo run --release -p vcad-kernel-raytrace --features gpu --example arm_bench -- DIR 400x300 600x450 585x780 800x600`. Conditions:

- Renderer defaults, with edges and stylise off. Draft frames run at the renderer's frame-1 depth (2).
- The GPU was otherwise idle (IOAccelerator utilisation 3–16%). CPU load average was 7–12 from other sessions, but the run is GPU-bound.
- Each frame time is submit to `device.poll(wait)`, with no readback, as the median of 60 frames.

| Resolution | Pixels | Draft frame, 1 spp, median (p90) | 64 spp, still | Pose upload, full slab rewrite (old way; ~0.5 ms with the partial write) |
|---|---|---|---|---|
| 400×300 | 120k | **14.4 ms** (15.0) | **0.97 s** | 5.4 ms |
| 600×450 (quarter of 1200×900) | 270k | **32.4 ms** (34.7) | **2.08 s** | 5.5 ms |
| 585×780 (quarter of an iPhone portrait canvas at 3×) | 456k | **54.9 ms** (59.1) | **3.64 s** | 5.9 ms |
| 800×600 | 480k | **59.7 ms** (61.0) | **3.69 s** | 6.1 ms |

The tracer runs at about 8 M paths/s, linear in pixels.

**The cost is in the integrator, not the geometry.** Each control below was run at 400×300 and holds the draft time between 12.6 and 14.9 ms:

| Control | Draft time at 400×300 |
|---|---|
| The tool link alone (3.9k triangles, mostly sky on screen) | 13.7 ms |
| Base + turret only (52k triangles) | 14.9 ms |
| `max_depth` 1 | 13.8 ms |
| No lights, no ground, depth 1, the tool alone | 12.6 ms |

About 100 ns per pixel is a fixed cost of the main `integrator.wgsl` dispatch. ReSTIR and the refine pass are off. Triangle count, bounce count and lights barely move it. Two likely suspects, both unprofiled: register pressure or occupancy in the 2,800-line uber-shader, and the by-value `array<f32, 32>` surface params copied per intersection. **This is the lever for phones, not the BVH:** a slim draft kernel (primary hit plus one shadow ray) or a profiled integrator.

### Phone: not measured

WebGPU needs a secure context. A page served to the phone over a LAN IP gets no `navigator.gpu`, and a simulator does not stand in for a phone GPU. No wasm viewer page exists yet to put on one. Measuring it needs:

- the small viewer below, built and served over HTTPS (a tunnel, or a local cert the phone trusts);
- Safari on iOS 26+, or Chrome on Android;
- someone to open it on the device.

**Extrapolation, not a measurement.** The M4 Max has 40 GPU cores and an A18 Pro has 6, on a similar architecture and similar clocks. Expect a phone to run **about 7× slower**:

- about 100 ms per 1 spp draft at 400×300, so about 10 fps while dragging;
- about 7 s to 64 spp at 400×300;
- about 25 s at the 585×780 portrait size.

**Verdict: Mac yes; phone unknown until measured.** The 7× is a core-count ratio, not a run. If it holds, rung 3 at 400×300 settles in seconds and rung 4 drafts at about 10 fps. That makes the integrator speed-up above the deciding work for rung 4. The turntable-frame fallback the design already plans covers devices that fail.

### Baked scene size (surfaces + BVH, no kernel WASM)

| Slab | Raw | gzip -9 | brotli -q11 |
|---|---|---|---|
| Triangles (64 B each) | 12.6 MB | | |
| BVH nodes (48 B each) | 6.5 MB | | |
| **Total** | **19.2 MB** | **3.12 MB** | **2.13 MB** |
| *Before: BRep layout (surface 144 B + face 80 B + BVH)* | *50.8 MB* | *5.14 MB* | *3.60 MB* |
| *For scale: the 8 STLs* | *9.9 MB* | *1.97 MB* | |

A mesh triangle used to ride the BRep layout: a 32-float "surface" plus a trim-less "face", 257 bytes with its share of the BVH. It now has its own 64-byte record (`GpuTriangle`: three corners, three octahedral normals in the padding a `vec3` leaves, material, instance) on its own buffer, reached through a new leaf kind, so a mesh scene has no surfaces or faces at all. That is 97 bytes per triangle with the BVH.

- The fifth binding came from folding the hole-loop sizes into the trim-vertex buffer, so the client still owns five and the browser's ten-buffer cap is untouched.
- The settled arm render differs from the old layout's by a mean of 0.008/255 (octahedral normals and sampling order), one pixel over 24/255.
- 1.2M triangles now fit a WebGPU-default 128 MiB binding; they did not before.
- Speed: no measurable change. Interleaved A/B at 600×450 on a loaded machine (load average 43), 64 spp batched: old 3.9 / 4.2 / 3.8 s, new 3.5 / 3.6 / 3.8 s. The integrator's fixed per-pixel cost still dominates. The frame-time table above is from the quiet machine and the old layout.
- Not done: indexed vertices (roughly halves the triangle buffer again) and a quantised BVH. The arm is also mostly analytic (plates, cylinders), so per-link BRep packing could be far smaller. That is not checked here: `GpuScene::from_brep` caps a packed part at 1024 surfaces, and nobody has counted the links' surfaces.

## Recommendation: `@vcad/viewer`

Ship **kosm-render's GPU tier compiled to wasm, plus the BRep geometry WGSL, plus a small loader.** The kernel wasm is not needed.

- **Runtime size: it builds for wasm32; size only.**
  - A probe crate calling kosm-render with `gpu` (device init, pipeline, `ResidentScene`, a render pass) compiles for wasm32: **1.25 MB raw, 355 KB gzip, 259 KB brotli** after `wasm-opt -Oz`.
  - No wasm-bindgen JS glue was generated (version mismatch) and it never ran in a browser.
  - That includes the integrator WGSL embedded as strings.
  - The BRep geometry WGSL (`surface.wgsl` + `brep.wgsl`) adds about 11 KB gzip.
  - A probe crate was used for this; it is not committed.
- **Don't reimplement the host side in JS.**
  - kosm's `gpu/` is about 6.9k lines of Rust: pipeline, resident scene, history/denoiser, budget.
  - The WGSL contract between them (bindings, uniforms layout, ReSTIR planes) changes with the renderer.
  - Porting it to TypeScript forks the renderer.
- **Bake offline.**
  - Per product, run `vcad export` → per-link mesh → `GpuScene::instanced` → write the five slabs plus a manifest. The manifest holds link names, the FK table, materials and the instance-record offset.
  - The configurator's "tool snaps to the arm" is one more instance whose parent is the wrist.
- **The loader:**
  1. Fetch the slabs (brotli).
  2. Build a `ResidentScene`.
  3. Each frame: FK in JS, write 816 bytes of instance records, reset if the pose changed, render 1 spp.
  4. When still, keep accumulating.

  The partial-write API it needs exists on the kosm branch above.
- **Before committing to rung 4:**
  1. Push the kosm `write_geometry` branch and bump vcad's pin. (Written; not pushed.)
  2. Profile the integrator's fixed ~100 ns per pixel, or add a draft kernel.
  3. ~~Switch to a compact triangle layout.~~ Done.
  4. Build the viewer page once and measure on a real phone over HTTPS.

  Item 4 is small. Item 2 is the unknown that decides whether live joint drag feels good on a phone.

## Reproduce

```bash
# links: one loon per rigid link + links.json (FK table, mm)
cd ~/Developer/rose/arm && ROSE_ARM=v10 uv run -q --with numpy --with manifold3d \
  --with trimesh --with scipy --with pillow \
  python <vcad>/docs/spikes/2026-12-instance-transforms/split_links.py OUT
for l in base turret upper upperd fore yoke wrist tool; do vcad export OUT/$l.loon OUT/$l.stl; done
cargo run --release -p vcad-kernel-raytrace --features gpu --example arm_bench -- OUT 400x300 600x450
cargo test -p vcad-kernel-raytrace --features gpu --test instanced_scene -- --ignored
# with the partial pose upload, against the local kosm branch (the flag goes before the subcommand)
cargo --config "patch.crates-io.kosm-render.path=\"$HOME/Developer/kosm-instance-write/crates/kosm-render\"" \
  run --release -p vcad-kernel-raytrace --features kosm-partial-write --example arm_bench -- OUT 400x300 600x450
```
