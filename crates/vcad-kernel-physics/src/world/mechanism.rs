//! Constraints on scalar joint coordinates in the CPU step.
//! All solver quantities are in SI, including mixed rack-and-pinion ratios.

use std::collections::BTreeMap;

use phyz::math::{DMat, DVec};
use vcad_ir::Joint;

use super::{convert_state_to_physics, PhysicsError, PhysicsWorld};

/// Passive forces on a scalar joint, configured with [`PhysicsWorld::set_joint_dynamics`].
/// Zero defaults leave an uncoupled axis free and a coupling rigid.
#[derive(Debug, Clone, Copy, Default)]
pub struct JointDynamics {
    /// Zero-force spring coordinate in degrees or mm, in the joint's own frame.
    pub rest_position: f64,
    /// Spring constant in N·m/rad or N/m.
    pub stiffness: f64,
    /// Viscous loss in N·m·s/rad or N·s/m.
    pub damping: f64,
    /// Maximum opposing torque (N·m) or force (N), including at rest.
    pub dry_friction: f64,
    /// Total free play in follower degrees or mm, centered on the ideal mesh.
    /// Only valid on the follower of a joint coupling.
    pub backlash: f64,
}

#[derive(Clone, Copy)]
struct Axis {
    q: usize,
    v: usize,
    unit: f64,
    limits: Option<[f64; 2]>,
}

struct Coupling {
    driver: Axis,
    follower: Axis,
    ratio: f64,
    offset: f64,
}

#[derive(Default)]
pub(super) struct Mechanism {
    links: Vec<Coupling>,
    axes: BTreeMap<usize, (Axis, JointDynamics)>,
}

impl Mechanism {
    pub(super) fn scale_losses(&mut self, v: usize, scale: f64) {
        if let Some((_, p)) = self.axes.get_mut(&v) {
            p.damping *= scale;
            p.dry_friction *= scale;
        }
    }
}

impl PhysicsWorld {
    /// Replace this joint's passive settings for subsequent CPU steps.
    /// These are runtime properties, independent of the actuator's effort
    /// limit. They are not saved to the document or exported to GPU batches.
    pub fn set_joint_dynamics(
        &mut self,
        id: &str,
        settings: JointDynamics,
    ) -> Result<(), PhysicsError> {
        let axis = self.scalar_axis(id)?;
        let JointDynamics {
            stiffness,
            damping,
            dry_friction,
            backlash,
            rest_position,
        } = settings;
        if !rest_position.is_finite()
            || [stiffness, damping, dry_friction, backlash]
                .iter()
                .any(|x| !x.is_finite() || *x < 0.)
        {
            return Err(PhysicsError::InvalidJoint(format!(
                "invalid passive properties on {id}"
            )));
        }
        if backlash > 0. && !self.mechanism.links.iter().any(|c| c.follower.v == axis.v) {
            return Err(PhysicsError::InvalidJoint(format!(
                "backlash requires a coupled follower: {id}"
            )));
        }
        if stiffness == 0.
            && damping == 0.
            && dry_friction == 0.
            && !self
                .mechanism
                .links
                .iter()
                .any(|c| c.follower.v == axis.v || c.driver.v == axis.v)
        {
            self.mechanism.axes.remove(&axis.v);
        } else {
            self.mechanism.axes.insert(axis.v, (axis, settings));
        }
        Ok(())
    }

    fn scalar_axis(&self, id: &str) -> Result<Axis, PhysicsError> {
        let (q, v, n, _) = self
            .joint_addressing(id)
            .ok_or_else(|| PhysicsError::MissingJoint(id.to_owned()))?;
        if n != 1 {
            return Err(PhysicsError::InvalidJoint(format!(
                "{id} needs one degree of freedom"
            )));
        }
        let body = &self.model.bodies[self.joint_to_index[id]];
        let limits = self.model.joints[body.joint_idx].limits;
        if limits.is_some_and(|[lo, hi]| lo.is_nan() || hi.is_nan() || lo > hi) {
            return Err(PhysicsError::InvalidJoint(format!(
                "invalid limits on {id}"
            )));
        }
        Ok(Axis {
            q,
            v,
            unit: convert_state_to_physics(&self.joint_kinds[id], 1.),
            limits,
        })
    }

    pub(super) fn bind_couplings(&mut self, joints: &[Joint]) -> Result<(), PhysicsError> {
        let mut pending = BTreeMap::new();
        for j in joints {
            let Some(c) = &j.coupling else { continue };
            let driver = self.scalar_axis(&c.driver)?;
            let follower = self.scalar_axis(&j.id)?;
            let ratio = c.ratio * follower.unit / driver.unit;
            let offset = c.offset * follower.unit;
            if !ratio.is_finite() || !offset.is_finite() {
                return Err(PhysicsError::InvalidJoint(format!(
                    "non-finite coupling on {}",
                    j.id
                )));
            }
            pending.insert(
                follower.v,
                Coupling {
                    driver,
                    follower,
                    ratio,
                    offset,
                },
            );
        }
        // Resolve chains even if a follower precedes its driver in the IR.
        // A closed cycle cannot define the independent speed of a gear train.
        while !pending.is_empty() {
            let key = pending
                .iter()
                .find(|(_, c)| !pending.contains_key(&c.driver.v))
                .map(|(&v, _)| v)
                .ok_or_else(|| PhysicsError::InvalidJoint("cyclic joint coupling".into()))?;
            let c = pending.remove(&key).unwrap();
            let initial = c.ratio * self.state.q[c.driver.q] + c.offset;
            if !initial.is_finite() {
                return Err(PhysicsError::InvalidJoint(
                    "invalid coupled position".into(),
                ));
            }
            self.state.q[c.follower.q] = initial;
            for axis in [c.driver, c.follower] {
                if axis
                    .limits
                    .is_some_and(|[lo, hi]| self.state.q[axis.q] < lo || self.state.q[axis.q] > hi)
                {
                    return Err(PhysicsError::InvalidJoint(
                        "coupled position outside joint limits".into(),
                    ));
                }
                self.mechanism
                    .axes
                    .entry(axis.v)
                    .or_insert((axis, JointDynamics::default()));
            }
            self.mechanism.links.push(c);
        }
        Ok(())
    }

    pub(super) fn solve_mechanism(&mut self, dt: f64) {
        if self.mechanism.axes.is_empty() || dt <= 0. {
            return;
        }
        // Use the full joint-space inertia, including shared moving parents.
        // A velocity assignment to the follower would lose the back reaction.
        let mut mass = phyz::rigid::crba(&self.model, &self.state);
        // Match ABA's implicit diagonal for passive losses already in phyz.
        for (i, joint) in self.model.joints.iter().enumerate() {
            for k in 0..joint.ndof() {
                let v = self.model.v_offsets[i] + k;
                mass[(v, v)] += dt * joint.damping;
            }
        }
        if let Some(diag) = phyz::rigid::implicit_friction_diag(&self.model, &self.state) {
            for i in 0..diag.len() {
                mass[(i, i)] += diag[i];
            }
        }
        let Some(mut response) = mass.try_inverse() else {
            return;
        };
        let q = &self.state.q;
        let v = &mut self.state.v;
        let mut bounds = Vec::new();
        for c in &self.mechanism.links {
            let mut row = DVec::zeros(v.len());
            row[c.follower.v] = 1.;
            row[c.driver.v] = -c.ratio;
            let gap = q[c.follower.q] - c.ratio * q[c.driver.q] - c.offset;
            let half = self.mechanism.axes[&c.follower.v].1.backlash * c.follower.unit / 2.;
            if half > 0. {
                bounds.push(Bound::travel(row, gap, [-half, half], dt));
            } else {
                constrain(v, &mut response, &row, -gap / dt, 0.);
            }
        }
        for (axis, p) in self.mechanism.axes.values() {
            let mut row = DVec::zeros(v.len());
            row[axis.v] = 1.;
            let drag = p.damping + dt * p.stiffness;
            if drag > 0. {
                // Backward Euler: impulse = -dt (k (q - rest) + (d + dt k) v').
                let error = q[axis.q] - axis.unit * p.rest_position;
                constrain(
                    v,
                    &mut response,
                    &row,
                    -p.stiffness * error / drag,
                    1. / (dt * drag),
                );
            }
            if p.dry_friction > 0. {
                bounds.push(Bound {
                    row: row.clone(),
                    speed: [0., 0.],
                    max_impulse: dt * p.dry_friction,
                });
            }
            if let Some(limits) = axis.limits {
                bounds.push(Bound::travel(row, q[axis.q], limits, dt));
            }
        }
        solve_bounds(v, &response, bounds);
    }
}

// Solve J v' + softness · impulse = target. Eliminate this direction
// from the inverse mass so later rows cannot break earlier gear meshes.
fn constrain(v: &mut DVec, response: &mut DMat, row: &DVec, target: f64, softness: f64) {
    let delta = response.mul_vec(row);
    let denom = row.dot(&delta) + softness;
    if denom <= 0. {
        return;
    }
    let impulse = (target - row.dot(v)) / denom;
    for i in 0..v.len() {
        v[i] += delta[i] * impulse;
        for j in 0..v.len() {
            response[(i, j)] -= delta[i] * delta[j] / denom;
        }
    }
}

// A stop bounds next-step travel. Dry friction instead targets zero speed
// with a finite impulse budget shared by all iterations of this step.
struct Bound {
    row: DVec,
    speed: [f64; 2],
    max_impulse: f64,
}

impl Bound {
    fn travel(row: DVec, q: f64, limits: [f64; 2], dt: f64) -> Self {
        Self {
            row,
            speed: limits.map(|x| (x - q) / dt),
            max_impulse: f64::INFINITY,
        }
    }
}

fn solve_bounds(v: &mut DVec, response: &DMat, bounds: Vec<Bound>) {
    if bounds.is_empty() {
        return;
    }
    // Projected Gauss-Seidel in the remaining mobility after the springs and
    // rigid couplings. Remove the row's prior impulse before testing whether
    // it should stick, slide, or release a flank when the load reverses.
    let mut rows: Vec<_> = bounds
        .into_iter()
        .filter_map(|b| {
            let delta = response.mul_vec(&b.row);
            let d = b.row.dot(&delta);
            (d > 0.).then_some((b, delta, d, 0.))
        })
        .collect();
    for _ in 0..64 {
        let mut change: f64 = 0.;
        for (b, delta, d, previous) in &mut rows {
            let free = b.row.dot(v) - *d * *previous;
            let target = free.clamp(b.speed[0], b.speed[1]);
            let impulse = ((target - free) / *d).clamp(-b.max_impulse, b.max_impulse);
            let step = impulse - *previous;
            *previous = impulse;
            for i in 0..v.len() {
                v[i] += delta[i] * step;
                change = change.max((delta[i] * step).abs());
            }
        }
        if change < 1e-12 {
            break;
        }
    }
}
