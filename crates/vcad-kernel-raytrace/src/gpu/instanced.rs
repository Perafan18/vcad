//! Rigid instances traced through a per-instance matrix (spike, 2026-12).
//!
//! [`GpuScene::placed`] bakes a placement into the packed surfaces, which is
//! a pass over every surface and node — and for triangle surfaces it does
//! not move the vertices at all (`SURFACE_SLOTS` has no triangle entry), so a
//! mesh part cannot be re-posed that way without re-packing it. This module
//! is the other trade: each part keeps its own BVH (a BLAS) in its own
//! frame, and the shader moves the *ray* into that frame. Re-posing an
//! instance rewrites two 48-byte records and nothing else.
//!
//! # Where the instances live
//!
//! kosm-render gives a geometry module five storage bindings and this crate
//! already uses all five (browsers guarantee ten per stage; the renderer
//! takes the other five). So there is no sixth buffer for instances. They
//! ride at the front of the BVH-node slab instead, in node-shaped records:
//!
//! ```text
//! node 0          header: is_leaf = 2 (INSTANCED), left_or_first = count,
//!                 aabb = union of the instances' world bounds
//! node 1 + 2i     instance i: aabb = world bounds, left_or_first = BLAS root
//! node 2 + 2i     instance i: world -> local as three rows of a 3x4 matrix,
//!                 in aabb_min, aabb_max and the four u32 fields (bitcast)
//! node 1 + 2n ..  every BLAS, back to back, child indices absolute
//! ```
//!
//! A non-instanced scene's node 0 is a real root with `is_leaf` 0 or 1, so
//! the shader tells the two apart by node 0 alone and the old path is
//! untouched. Each face records its instance in `GpuFace::_pad2[0]` and each
//! mesh triangle in `GpuTriangle::instance`, which is how `hit_normal` finds the rotation back to world without widening
//! `RayHit` (that struct belongs to kosm-render).
//!
//! Instances are walked linearly. At the eight links of an arm a top-level
//! BVH would cost more in traversal than the AABB tests it saves; one is a
//! straightforward addition if a scene ever has hundreds.

use vcad_kernel_math::{Point3, Transform, Vec3};

use super::buffers::{GpuBvhNode, GpuScene, NODE_LEAF_TRIANGLES};

/// Which geometry slab the instance records are at the front of (the BVH
/// nodes: third of the five `GpuGeometry::slabs`).
pub const INSTANCE_SLAB: usize = 2;

/// `is_leaf` value of node 0 in an instanced scene.
pub const NODE_INSTANCED: u32 = 2;

impl GpuScene {
    /// Pack `parts` as rigid instances, each traced in its own frame.
    ///
    /// Every part starts at the identity placement; move one with
    /// [`Self::set_instance_transform`]. Lights are re-derived from the
    /// union bounds exactly as [`Self::merge`] does; replace them after.
    pub fn instanced(parts: Vec<GpuScene>) -> Self {
        let n = parts.len() as u32;
        let header_len = 1 + 2 * n;
        let mut out = GpuScene {
            surfaces: Vec::new(),
            faces: Vec::new(),
            materials: Vec::new(),
            bvh_nodes: vec![GpuBvhNode::zeroed_node(); header_len as usize],
            trim_verts: Vec::new(),
            triangles: Vec::new(),
            face_index_map: std::collections::HashMap::new(),
            environment: None,
            lights: Vec::new(),
        };
        out.bvh_nodes[0].is_leaf = NODE_INSTANCED;
        out.bvh_nodes[0].left_or_first = n;

        for (i, part) in parts.into_iter().enumerate() {
            let surface_offset = out.surfaces.len() as u32;
            let face_offset = out.faces.len() as u32;
            let material_offset = out.materials.len() as u32;
            let node_offset = out.bvh_nodes.len() as u32;
            let trim_offset = out.trim_verts.len() as u32;
            let tri_offset = out.triangles.len() as u32;

            out.bvh_nodes[1 + 2 * i].left_or_first = node_offset;
            out.faces.extend(part.faces.iter().map(|f| {
                let mut f = *f;
                f.surface_idx += surface_offset;
                f.material_idx += material_offset;
                f.trim_start += trim_offset;
                f.inner_start += trim_offset;
                f.inner_desc_start += trim_offset;
                f._pad2[0] = i as u32;
                f
            }));
            out.bvh_nodes.extend(part.bvh_nodes.iter().map(|nd| {
                let mut nd = *nd;
                if nd.is_leaf == 1 {
                    nd.left_or_first += face_offset;
                } else if nd.is_leaf == NODE_LEAF_TRIANGLES {
                    nd.left_or_first += tri_offset;
                } else {
                    nd.left_or_first += node_offset;
                    nd.right_or_count += node_offset;
                }
                nd
            }));
            out.surfaces.extend(part.surfaces);
            out.materials.extend(part.materials);
            out.trim_verts.extend(part.trim_verts);
            out.triangles.extend(part.triangles.iter().map(|t| {
                let mut t = *t;
                t.material_idx += material_offset;
                t.instance = i as u32;
                t
            }));
            if out.environment.is_none() {
                out.environment = part.environment;
            }
            out.set_instance_transform(i, &Transform::identity());
        }
        out.lights = super::buffers::studio_lights_for_bvh(&out.bvh_nodes);
        out
    }

    /// Number of instances, or 0 for a scene that is not instanced.
    pub fn instance_count(&self) -> usize {
        match self.bvh_nodes.first() {
            Some(h) if h.is_leaf == NODE_INSTANCED => h.left_or_first as usize,
            _ => 0,
        }
    }

    /// Place instance `i` at `to_world`. Must be rigid (rotation +
    /// translation): `t` is preserved between frames only because the
    /// direction is not renormalised, and normals go back by the transpose.
    ///
    /// Touches nodes `0`, `1 + 2i` and `2 + 2i` only — the bytes a viewer
    /// would re-upload per frame are `(1 + 2n) * 48`.
    pub fn set_instance_transform(&mut self, i: usize, to_world: &Transform) {
        let n = self.instance_count();
        assert!(i < n, "instance {i} out of range ({n})");
        let root = self.bvh_nodes[1 + 2 * i].left_or_first as usize;
        let blas = self.bvh_nodes[root];
        let (lo, hi) = world_aabb(blas.aabb_min, blas.aabb_max, to_world);
        let rec = &mut self.bvh_nodes[1 + 2 * i];
        rec.aabb_min = [lo[0], lo[1], lo[2], 0.0];
        rec.aabb_max = [hi[0], hi[1], hi[2], 0.0];

        let inv = to_world
            .inverse()
            .expect("instance transform must be invertible");
        let ex = inv.apply_vec(&Vec3::new(1.0, 0.0, 0.0));
        let ey = inv.apply_vec(&Vec3::new(0.0, 1.0, 0.0));
        let ez = inv.apply_vec(&Vec3::new(0.0, 0.0, 1.0));
        let o = inv.apply_point(&Point3::new(0.0, 0.0, 0.0));
        let row = |k: usize| -> [f32; 4] {
            let c = |v: &Vec3| [v.x, v.y, v.z][k] as f32;
            [c(&ex), c(&ey), c(&ez), [o.x, o.y, o.z][k] as f32]
        };
        let (r0, r1, r2) = (row(0), row(1), row(2));
        let m = &mut self.bvh_nodes[2 + 2 * i];
        m.aabb_min = r0;
        m.aabb_max = r1;
        m.left_or_first = r2[0].to_bits();
        m.right_or_count = r2[1].to_bits();
        m.is_leaf = r2[2].to_bits();
        m._pad = r2[3].to_bits();

        // Header bounds: the union, so the studio rig and anything else that
        // reads node 0 as "the scene's bounds" keeps working.
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for k in 0..n {
            let r = &self.bvh_nodes[1 + 2 * k];
            for a in 0..3 {
                lo[a] = lo[a].min(r.aabb_min[a]);
                hi[a] = hi[a].max(r.aabb_max[a]);
            }
        }
        self.bvh_nodes[0].aabb_min = [lo[0], lo[1], lo[2], 0.0];
        self.bvh_nodes[0].aabb_max = [hi[0], hi[1], hi[2], 0.0];
    }

    /// Size of the instance records: what a per-frame pose update has to
    /// upload (nodes `0 ..= 2n`).
    pub fn instance_record_bytes(&self) -> usize {
        (1 + 2 * self.instance_count()) * std::mem::size_of::<GpuBvhNode>()
    }

    /// The instance records themselves, for
    /// `ResidentScene::write_geometry(ctx, INSTANCE_SLAB, 0, ..)`: after
    /// [`Self::set_instance_transform`], this is everything that changed.
    pub fn instance_records(&self) -> &[u8] {
        let n = 1 + 2 * self.instance_count();
        bytemuck::cast_slice(&self.bvh_nodes[..n.min(self.bvh_nodes.len())])
    }
}

impl GpuBvhNode {
    fn zeroed_node() -> Self {
        bytemuck::Zeroable::zeroed()
    }
}

fn world_aabb(min: [f32; 4], max: [f32; 4], t: &Transform) -> ([f32; 3], [f32; 3]) {
    let mut lo = [f32::INFINITY; 3];
    let mut hi = [f32::NEG_INFINITY; 3];
    for c in 0..8 {
        let p = Point3::new(
            if c & 1 == 0 { min[0] } else { max[0] } as f64,
            if c & 2 == 0 { min[1] } else { max[1] } as f64,
            if c & 4 == 0 { min[2] } else { max[2] } as f64,
        );
        let q = t.apply_point(&p);
        for (k, v) in [q.x, q.y, q.z].into_iter().enumerate() {
            lo[k] = lo[k].min(v as f32);
            hi[k] = hi[k].max(v as f32);
        }
    }
    (lo, hi)
}
