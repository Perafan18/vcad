//! Constraints on scalar joint coordinates in the CPU step.
//! All solver quantities are in SI, including mixed rack-and-pinion ratios.

use std::collections::BTreeMap;

use phyz::math::{DMat, DVec};
use vcad_ir::Joint;

use super::{convert_state_to_physics, PhysicsError, PhysicsWorld};
use PhysicsError::MechanismSolve;

pub use vcad_ir::JointDynamics;

mod contacts;
pub use contacts::{ContactPair, PairImpulse};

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

impl Coupling {
    fn gap(&self, q: &DVec) -> f64 {
        let nominal = self.ratio * q[self.driver.q] + self.offset;
        q[self.follower.q] - nominal
    }

    fn half_play(&self, backlash: f64) -> f64 {
        backlash * self.follower.unit / 2.
    }
}

#[derive(Default)]
pub(super) struct Mechanism {
    links: Vec<Coupling>,
    pairs: Vec<contacts::Pair>,
    pub(super) impulses: Vec<PairImpulse>,
    axes: BTreeMap<usize, (Axis, JointDynamics)>,
}

impl Mechanism {
    pub(super) fn is_active(&self) -> bool {
        !self.axes.is_empty() || !self.pairs.is_empty()
    }

    pub(super) fn scale_losses(&mut self, v: usize, scale: f64) {
        if let Some((_, p)) = self.axes.get_mut(&v) {
            p.damping *= scale;
            p.dry_friction *= scale;
        }
    }
}

impl PhysicsWorld {
    /// Replace this joint's passive settings for subsequent CPU steps.
    /// This override lasts for this world only. Edit `Joint::dynamics` on
    /// the source document to persist a setting across reloads and resets.
    /// If the current pose does not fit the requested backlash, the entire
    /// edit is rejected. Reposition the pair inside the new clearance first.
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
        if let Some(link) = self.mechanism.links.iter().find(|c| c.follower.v == axis.v) {
            // Closing a gap by velocity projection would inject a speed
            // proportional to 1/dt, even when both shafts are at rest.
            let q = &self.state.q;
            let gap = link.gap(q);
            let roundoff = 8. * f64::EPSILON * (1. + q[axis.q].abs() + link.offset.abs());
            if !gap.is_finite() || gap.abs() > link.half_play(backlash) + roundoff {
                return Err(PhysicsError::InvalidJoint(format!(
                    "current pose outside requested backlash on {id}"
                )));
            }
        } else if backlash > 0. {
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

    pub(super) fn solve_mechanism(&mut self, dt: f64) -> Result<f64, PhysicsError> {
        if !self.mechanism.is_active() {
            return Ok(dt);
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
        let mut response = mass
            .try_inverse()
            .ok_or(MechanismSolve("singular joint-space mass matrix"))?;
        if !response.as_slice().iter().all(|x| x.is_finite()) {
            return Err(MechanismSolve("non-finite inverse mass matrix"));
        }
        let q = &self.state.q;
        let v = &mut self.state.v;
        if !q
            .as_slice()
            .iter()
            .chain(v.as_slice())
            .all(|x| x.is_finite())
        {
            return Err(MechanismSolve("non-finite position or velocity"));
        }
        let mut bounds = Vec::new();
        for c in &self.mechanism.links {
            let mut row = DVec::zeros(v.len());
            row[c.follower.v] = 1.;
            row[c.driver.v] = -c.ratio;
            let gap = c.gap(q);
            if !gap.is_finite() {
                return Err(MechanismSolve("non-finite coupling gap"));
            }
            let half = c.half_play(self.mechanism.axes[&c.follower.v].1.backlash);
            if half > 0. {
                bounds.push(Bound::travel(row, gap, [-half, half], dt));
            } else {
                constrain(v, &mut response, &row, -gap / dt, 0.)?;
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
                )?;
            }
            if p.dry_friction > 0. {
                bounds.push(Bound {
                    row: row.clone(),
                    speed: [0., 0.],
                    max_impulse: dt * p.dry_friction,
                    impulse: 0.,
                });
            }
            if let Some(limits) = axis.limits {
                bounds.push(Bound::travel(row, q[axis.q], limits, dt));
            }
        }
        if self.mechanism.pairs.is_empty() {
            solve_bounds(v, &response, &mut bounds)?;
            return Ok(dt);
        }
        // A passive setting is not required for a contacted axis to have
        // travel limits. Include those stops in the impulse projection too.
        for (j, joint) in self.model.joints.iter().enumerate() {
            let index = self.model.v_offsets[j];
            if joint.ndof() != 1 || self.mechanism.axes.contains_key(&index) {
                continue;
            }
            if let Some(limits) = joint.limits {
                let mut row = DVec::zeros(v.len());
                row[index] = 1.;
                bounds.push(Bound::travel(row, q[self.model.q_offsets[j]], limits, dt));
            }
        }
        contacts::advance(self, &response, bounds, dt)
    }

    pub(super) fn check_contact_gaps(&self) -> Result<(), PhysicsError> {
        for pair in &self.mechanism.pairs {
            pair.checked_surface(self)?;
        }
        Ok(())
    }
}

// Solve J v' + softness · impulse = target. Eliminate this direction
// from the inverse mass so later rows cannot break earlier gear meshes.
fn constrain(
    v: &mut DVec,
    response: &mut DMat,
    row: &DVec,
    target: f64,
    softness: f64,
) -> Result<(), PhysicsError> {
    let delta = response.mul_vec(row);
    let denom = row.dot(&delta) + softness;
    if !denom.is_finite() || denom <= 0. {
        return Err(MechanismSolve("invalid effective inertia for a constraint"));
    }
    let impulse = (target - row.dot(v)) / denom;
    if !impulse.is_finite() {
        return Err(MechanismSolve("non-finite constraint impulse"));
    }
    for i in 0..v.len() {
        v[i] += delta[i] * impulse;
        for j in 0..v.len() {
            response[(i, j)] -= delta[i] * delta[j] / denom;
        }
    }
    Ok(())
}

// A stop bounds next-step travel. Dry friction instead targets zero speed
// with a finite impulse budget shared by all iterations of this step.
struct Bound {
    row: DVec,
    speed: [f64; 2],
    max_impulse: f64,
    impulse: f64,
}

impl Bound {
    fn travel(row: DVec, q: f64, limits: [f64; 2], dt: f64) -> Self {
        Self {
            row,
            speed: limits.map(|x| (x - q) / dt),
            max_impulse: f64::INFINITY,
            impulse: 0.,
        }
    }
}

fn solve_bounds(v: &mut DVec, response: &DMat, bounds: &mut [Bound]) -> Result<(), PhysicsError> {
    if bounds.is_empty() {
        return Ok(());
    }
    // Projected Gauss-Seidel in the remaining mobility after the springs and
    // rigid couplings. Remove the row's prior impulse before testing whether
    // it should stick, slide, or release a flank when the load reverses.
    let mut rows = Vec::with_capacity(bounds.len());
    for b in bounds {
        if b.speed[0].is_nan() || b.speed[1].is_nan() || b.speed[0] > b.speed[1] {
            return Err(MechanismSolve("invalid constraint velocity range"));
        }
        b.impulse = 0.;
        let delta = response.mul_vec(&b.row);
        let d = b.row.dot(&delta);
        if !d.is_finite() {
            return Err(MechanismSolve("non-finite response at a joint bound"));
        }
        if d <= 0. {
            // An earlier rigid constraint can remove all mobility on this axis.
            let speed = b.row.dot(v);
            if speed < b.speed[0] || speed > b.speed[1] {
                return Err(MechanismSolve("incompatible joint bounds"));
            }
            continue;
        }
        rows.push((b, delta, d));
    }
    for _ in 0..64 {
        let mut change: f64 = 0.;
        for (b, delta, d) in &mut rows {
            let free = b.row.dot(v) - *d * b.impulse;
            let target = free.clamp(b.speed[0], b.speed[1]);
            let impulse = ((target - free) / *d).clamp(-b.max_impulse, b.max_impulse);
            let step = impulse - b.impulse;
            if !step.is_finite() {
                return Err(MechanismSolve("non-finite bound impulse"));
            }
            b.impulse = impulse;
            for i in 0..v.len() {
                v[i] += delta[i] * step;
                change = change.max((delta[i] * step).abs());
            }
        }
        if change < 1e-12 {
            return Ok(());
        }
    }
    Err(MechanismSolve(
        "joint bounds did not converge in 64 iterations",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflicting_stops_cannot_return_the_last_iterate_as_a_solution() {
        // Each stop can be satisfied alone, but not both on the same axis.
        let stop =
            |position| Bound::travel(DVec::from_vec(vec![1.]), 0., [position, position], 0.001);
        let mut v = DVec::zeros(1);
        let err =
            solve_bounds(&mut v, &DMat::identity(1), &mut [stop(0.), stop(0.001)]).unwrap_err();
        assert!(err.to_string().contains("did not converge"));
    }
}
