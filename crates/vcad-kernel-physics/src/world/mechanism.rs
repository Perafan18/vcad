//! Constraints on scalar joint coordinates in the CPU step.
//! All solver quantities are in SI, including mixed rack-and-pinion ratios.

use std::collections::BTreeMap;

use phyz::math::{DMat, DVec};
use vcad_ir::Joint;

use super::{convert_state_to_physics, PhysicsError, PhysicsWorld};

#[derive(Clone, Copy)]
struct Axis {
    q: usize,
    v: usize,
    unit: f64,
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
}

impl PhysicsWorld {
    fn scalar_axis(&self, id: &str) -> Result<Axis, PhysicsError> {
        let (q, v, n, _) = self
            .joint_addressing(id)
            .ok_or_else(|| PhysicsError::MissingJoint(id.to_owned()))?;
        if n != 1 {
            return Err(PhysicsError::InvalidJoint(format!(
                "{id} needs one degree of freedom"
            )));
        }
        Ok(Axis {
            q,
            v,
            unit: convert_state_to_physics(&self.joint_kinds[id], 1.),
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
            self.state.q[c.follower.q] = c.ratio * self.state.q[c.driver.q] + c.offset;
            self.mechanism.links.push(c);
        }
        Ok(())
    }

    pub(super) fn solve_mechanism(&mut self, dt: f64) {
        if self.mechanism.links.is_empty() || dt <= 0. {
            return;
        }
        // Use the full joint-space inertia, including shared moving parents.
        // A velocity assignment to the follower would lose the back reaction.
        let mass = phyz::rigid::crba(&self.model, &self.state);
        let Some(mut response) = mass.try_inverse() else {
            return;
        };
        let q = &self.state.q;
        let v = &mut self.state.v;
        for c in &self.mechanism.links {
            let mut row = DVec::zeros(v.len());
            row[c.follower.v] = 1.;
            row[c.driver.v] = -c.ratio;
            let gap = q[c.follower.q] - c.ratio * q[c.driver.q] - c.offset;
            constrain(v, &mut response, &row, -gap / dt);
        }
    }
}

// Solve J v' = target with an impulse along Jᵀ. Eliminate this direction
// from the inverse mass so later rows cannot break earlier gear meshes.
fn constrain(v: &mut DVec, response: &mut DMat, row: &DVec, target: f64) {
    let delta = response.mul_vec(row);
    let denom = row.dot(&delta);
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
