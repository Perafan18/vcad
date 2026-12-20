//! Explicit, frictionless body pairs for scalar CPU mechanisms.
//! Re-evaluate separation and relative point Jacobians at predicted
//! impacts. Normal impulses use the same projected mobility as stops.

use super::{solve_bounds, Bound, DMat, DVec, MechanismSolve, PhysicsError, PhysicsWorld};
use phyz::math::{Mat3, Vec3};
use phyz::model::Attachment;
use phyz::ContactProblem;
use serde::{Deserialize, Serialize};
use vcad_ir::{CsgOp, Document};
use PhysicsError::InvalidContactPair;

/// One opt-in CPU contact. Both IDs refer to instances in the document.
/// Supply these settings again when constructing a new world.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContactPair {
    /// First instance.
    pub a: String,
    /// Second instance.
    pub b: String,
    /// Normal coefficient of restitution in [0, 1]. Zero means no bounce.
    #[serde(default)]
    pub restitution: f64,
    /// Suppress rebound below this approach speed in m/s. Full restitution
    /// at twice this speed. Zero disables the low-speed ramp.
    #[serde(default)]
    pub rest_speed: f64,
}

/// One positive normal impulse during the last successful CPU step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PairImpulse {
    /// Zero-based index in the supplied contact pair list.
    pub pair: usize,
    /// Linearized time of contact in seconds from the start of this step.
    pub time_in_step: f64,
    /// Closing speed just before projection, in m/s.
    pub approach_speed: f64,
    /// Magnitude in N·s. This is not a peak force.
    pub normal_impulse: f64,
}

impl PhysicsWorld {
    /// Build a CPU world with selected frictionless contacts. Supports fixed,
    /// revolute and slider trees. Each selected part must have one supported
    /// primitive collider. Pairs may be sphere/sphere, sphere/box in either
    /// order, or cylinders with parallel axes. All other pairs stay disabled.
    pub fn from_document_with_contacts(
        doc: &Document,
        pairs: &[ContactPair],
    ) -> Result<Self, PhysicsError> {
        let mut world = Self::from_document(doc)?;
        if !pairs.is_empty() && world.model.joints.iter().any(|j| j.ndof() > 1) {
            return Err(InvalidContactPair(
                "body pairs require scalar or fixed joints".into(),
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for spec in pairs {
            let invalid = |why: &str| InvalidContactPair(format!("{} / {}: {why}", spec.a, spec.b));
            if !(0.0..=1.0).contains(&spec.restitution)
                || !spec.rest_speed.is_finite()
                || spec.rest_speed < 0.
            {
                return Err(invalid("invalid restitution or rest speed"));
            }
            let a = Part::read(&world, doc, &spec.a)?;
            let b = Part::read(&world, doc, &spec.b)?;
            if a.body == b.body || !seen.insert((a.body.min(b.body), a.body.max(b.body))) {
                return Err(invalid("self contact or duplicate pair"));
            }
            let pair = Pair {
                a,
                b,
                restitution: spec.restitution,
                rest_speed: spec.rest_speed,
            };
            let surface = pair.surface(&world).map_err(|e| invalid(&e.to_string()))?;
            if !surface.gap.is_finite() || surface.gap < -1e-9 {
                return Err(invalid("initial overlap"));
            }
            world.mechanism.pairs.push(pair);
        }
        Ok(world)
    }

    /// Positive contact impulses in chronological order. Ground observations
    /// remain separate. An unsuccessful step retains the previous readings.
    pub fn pair_impulses(&self) -> &[PairImpulse] {
        &self.mechanism.impulses
    }
}

#[derive(Clone, Copy)]
enum Shape {
    Sphere(f64),
    Cylinder(f64, f64), // radius and half-length
    Box(Vec3),          // half-extents
}

struct Part {
    body: usize,
    center: Vec3,
    shape: Shape,
}

struct Pose {
    p: Vec3,
    rot: Mat3,
}

fn metres(v: &vcad_ir::Vec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z) * 0.001
}

impl Part {
    fn read(w: &PhysicsWorld, doc: &Document, id: &str) -> Result<Self, PhysicsError> {
        let missing = || PhysicsError::MissingInstance(id.into());
        let body = *w.instance_to_body.get(id).ok_or_else(missing)?;
        let instance = doc
            .instances
            .iter()
            .flatten()
            .find(|i| i.id == id)
            .ok_or_else(missing)?;
        let part = doc
            .part_defs
            .as_ref()
            .and_then(|defs| defs.get(&instance.part_def_id))
            .ok_or_else(|| PhysicsError::MissingPartDef(instance.part_def_id.clone()))?;
        let invalid =
            || InvalidContactPair(format!("{id} needs one translated sphere, cylinder or box"));
        let mut node = match part.colliders.as_deref() {
            None | Some([]) => part.root,
            Some([n]) => *n,
            _ => return Err(invalid()),
        };
        let mut center = Vec3::zeros();
        let positive = |x: f64| x.is_finite() && x > 0.;
        for _ in 0..doc.nodes.len() {
            let shape = match &doc.nodes.get(&node).ok_or_else(invalid)?.op {
                CsgOp::Translate { child, offset } => {
                    center += metres(offset);
                    node = *child;
                    continue;
                }
                // Native document snapshots can add identity wrappers.
                CsgOp::Rotate { child, angles } if [angles.x, angles.y, angles.z] == [0.; 3] => {
                    node = *child;
                    continue;
                }
                CsgOp::Scale { child, factor } if [factor.x, factor.y, factor.z] == [1.; 3] => {
                    node = *child;
                    continue;
                }
                CsgOp::Sphere { radius, .. } if positive(*radius) => Shape::Sphere(radius * 0.001),
                CsgOp::Cylinder { radius, height, .. }
                    if positive(*radius) && positive(*height) =>
                {
                    let h = height * 0.0005;
                    center.z += h;
                    Shape::Cylinder(radius * 0.001, h)
                }
                CsgOp::Cube { size } if [size.x, size.y, size.z].into_iter().all(positive) => {
                    let half = metres(size) * 0.5;
                    center += half;
                    Shape::Box(half)
                }
                _ => return Err(invalid()),
            };
            if !center.norm().is_finite() {
                return Err(invalid());
            }
            return Ok(Self {
                body,
                center,
                shape,
            });
        }
        Err(invalid())
    }
    fn pose(&self, w: &PhysicsWorld) -> Pose {
        let xf = &w.state.body_xform[self.body];
        let (r, t) = &w.body_part_frames[self.body];
        let rot = xf.rot.transpose().mul_mat(r);
        Pose {
            p: xf.pos + xf.rot.transpose().mul_vec(*t) + rot.mul_vec(self.center),
            rot,
        }
    }
}

pub(super) struct Pair {
    a: Part,
    b: Part,
    restitution: f64,
    rest_speed: f64,
}

pub(super) struct Surface {
    // From the second body toward the first. Positive speed separates.
    normal: Vec3,
    point: Vec3,
    gap: f64,
}

fn radial(d: Vec3, center: Vec3, radius: f64, sum: f64) -> Result<Surface, PhysicsError> {
    let distance = d.norm();
    if !distance.is_finite() || distance < 1e-14 {
        return Err(MechanismSolve("undefined contact normal"));
    }
    let normal = d / distance;
    Ok(Surface {
        normal,
        point: center - normal * radius,
        gap: distance - sum,
    })
}

fn sphere_box(center: Vec3, r: f64, b: &Pose, h: Vec3) -> Result<Surface, PhysicsError> {
    let p = b.rot.transpose().mul_vec(center - b.p);
    let nearest = Vec3::new(
        p.x.clamp(-h.x, h.x),
        p.y.clamp(-h.y, h.y),
        p.z.clamp(-h.z, h.z),
    );
    radial(b.rot.mul_vec(p - nearest), center, r, r)
}

fn cylinders(
    a: &Pose,
    ra: f64,
    ha: f64,
    b: &Pose,
    rb: f64,
    hb: f64,
) -> Result<Surface, PhysicsError> {
    let axis = a.rot.mul_vec(Vec3::z());
    if axis.cross(b.rot.mul_vec(Vec3::z())).norm() > 1e-8 {
        return Err(MechanismSolve("cylinder axes must stay parallel"));
    }
    let delta = a.p - b.p;
    let z = axis.dot(delta);
    let lateral = delta - axis * z;
    let r = lateral.norm();
    let side = r - ra - rb;
    let cap = z.abs() - ha - hb;
    let direction = axis * z.signum();
    if side > 0. && cap > 0. {
        // Disjoint in both directions: the nearest points are on the rims.
        let n = lateral / r;
        let gap = side.hypot(cap);
        return Ok(Surface {
            gap,
            normal: (n * side + direction * cap) / gap,
            point: a.p - n * ra - direction * ha,
        });
    }
    if cap > side {
        // A radial point in the intersection of the projected end disks.
        let point = a.p - direction * ha - lateral * (ra / (ra + rb));
        return Ok(Surface {
            gap: cap,
            normal: direction,
            point,
        });
    }
    // Midpoint of the shared axial interval on the barrels.
    let mid = 0.5 * ((z - ha).max(-hb) + (z + ha).min(hb));
    radial(lateral, a.p + axis * (mid - z), ra, ra + rb)
}

impl Pair {
    fn surface(&self, w: &PhysicsWorld) -> Result<Surface, PhysicsError> {
        use Shape::*;
        let (a, b) = (self.a.pose(w), self.b.pose(w));
        match (self.a.shape, self.b.shape) {
            (Sphere(r), Sphere(s)) => radial(a.p - b.p, a.p, r, r + s),
            (Sphere(r), Box(h)) => sphere_box(a.p, r, &b, h),
            (Box(h), Sphere(r)) => {
                let mut s = sphere_box(b.p, r, &a, h)?;
                s.normal = -s.normal;
                Ok(s)
            }
            (Cylinder(r, h), Cylinder(s, k)) => cylinders(&a, r, h, &b, s, k),
            _ => Err(MechanismSolve("unsupported contact geometry pair")),
        }
    }

    pub(super) fn checked_surface(&self, w: &PhysicsWorld) -> Result<Surface, PhysicsError> {
        let s = self.surface(w)?;
        if !s.gap.is_finite() || s.gap < -1e-6 {
            return Err(MechanismSolve(
                "invalid or excessive overlap, reduce the timestep",
            ));
        }
        Ok(s)
    }

    fn contact(&self, w: &PhysicsWorld) -> Result<Contact, PhysicsError> {
        let s = self.checked_surface(w)?;
        let j = phyz::rigid::relative_point_jacobian(
            &w.model,
            &w.state.body_xform,
            self.a.body,
            Attachment::Body(self.b.body),
            s.point,
        );
        let n = s.normal;
        let mut row = DVec::zeros(w.model.nv);
        for k in 0..row.len() {
            row[k] = n.x * j[(0, k)] + n.y * j[(1, k)] + n.z * j[(2, k)];
            if !row[k].is_finite() {
                return Err(MechanismSolve("non-finite contact Jacobian"));
            }
        }
        Ok(Contact {
            row,
            gap: s.gap.max(0.),
            restitution: self.restitution,
            rest_speed: self.rest_speed,
        })
    }
}

struct Contact {
    row: DVec,
    gap: f64,
    restitution: f64,
    rest_speed: f64,
}

// Advance to each prospective impact, recompute geometry there and project
// all touching pairs together. Recompute the stops and friction from the
// original free velocity plus *only* the accumulated body-pair impulses.
// This preserves the single dt-sized dry friction budget across impacts.
pub(super) fn advance(
    w: &mut PhysicsWorld,
    response: &DMat,
    mut bounds: Vec<Bound>,
    dt: f64,
) -> Result<f64, PhysicsError> {
    const TOUCH: f64 = 1e-12; // m
    const CLOSING: f64 = 1e-10; // m/s
    let mut base = w.state.v.clone();
    solve_bounds(&mut w.state.v, response, &mut bounds)?;
    let joint_rows = bounds.len();
    let mut elapsed = 0.;
    for _ in 0..64 {
        let contacts = w
            .mechanism
            .pairs
            .iter()
            .map(|pair| pair.contact(w))
            .collect::<Result<Vec<_>, _>>()?;
        let remaining = (dt - elapsed).max(0.);
        let first = contacts
            .iter()
            .filter_map(|c| {
                let approach = -c.row.dot(&w.state.v);
                (approach > CLOSING).then(|| if c.gap <= TOUCH { 0. } else { c.gap / approach })
            })
            .fold(f64::INFINITY, f64::min);
        if first > remaining {
            return Ok(remaining);
        }
        if first > 0. {
            // A closing tangent can miss a curved surface. Never transfer
            // momentum until the actual features are touching.
            phyz::rigid::integrate_configuration(
                &w.model,
                w.state.q.as_mut_slice(),
                w.state.v.as_slice(),
                first,
            );
            elapsed += first;
            w.state.body_xform = phyz::forward_kinematics(&w.model, &w.state).0;
            continue;
        }
        bounds.truncate(joint_rows);
        let mut active = Vec::new();
        for (index, c) in contacts.into_iter().enumerate() {
            if c.gap > TOUCH {
                continue;
            }
            let speed = (-c.row.dot(&w.state.v)).max(0.);
            let e = ContactProblem::effective_restitution(c.restitution, speed, c.rest_speed);
            active.push((index, speed));
            bounds.push(Bound {
                row: c.row,
                speed: [e * speed, f64::INFINITY],
                max_impulse: f64::INFINITY,
                impulse: 0.,
            });
        }
        w.state.v.clone_from(&base);
        solve_bounds(&mut w.state.v, response, &mut bounds)?;
        for ((pair, approach_speed), bound) in active.into_iter().zip(&bounds[joint_rows..]) {
            if bound.impulse > 0. {
                base += &(&response.mul_vec(&bound.row) * bound.impulse);
                w.mechanism.impulses.push(PairImpulse {
                    pair,
                    time_in_step: elapsed,
                    approach_speed,
                    normal_impulse: bound.impulse,
                });
            }
        }
    }
    Err(MechanismSolve(
        "contact iteration limit reached, reduce the timestep",
    ))
}
