//! CPU single-environment simulation pipeline.

use vcad_ir::Document;
use vcad_kernel_physics::{ContactPair, PairImpulse, PhysicsWorld};

use crate::error::SimError;
use crate::{RawState, StepResult};

/// CPU single-environment simulation pipeline.
///
/// Wraps `PhysicsWorld` from vcad-kernel-physics with a simplified
/// step/observe/reset API suitable for RL training loops.
pub struct SimPipeline {
    world: PhysicsWorld,
    doc: Document,
    pairs: Vec<ContactPair>,
    nv: usize,
}

impl SimPipeline {
    /// Create a simulation pipeline from a vcad Document.
    ///
    /// The document must contain assembly data (instances, joints, ground).
    pub fn from_document(doc: &Document) -> Result<Self, SimError> {
        Self::from_document_with_contacts(doc, &[])
    }

    /// Create a CPU pipeline that reinstates these body pairs on every reset.
    pub fn from_document_with_contacts(
        doc: &Document,
        pairs: &[ContactPair],
    ) -> Result<Self, SimError> {
        let world = PhysicsWorld::from_document_with_contacts(doc, pairs)?;
        let nv = world.joint_ids().len();
        Ok(Self {
            world,
            doc: doc.clone(),
            pairs: pairs.to_vec(),
            nv,
        })
    }

    /// Step the simulation with the given actions (torques).
    ///
    /// Actions are applied as direct torques to joints in alphabetical order
    /// by joint ID. Returns the resulting state.
    pub fn step(&mut self, actions: &[f64], dt: f32) -> Result<StepResult, SimError> {
        if actions.len() != self.nv {
            return Err(SimError::ActionMismatch {
                expected: self.nv,
                got: actions.len(),
            });
        }

        // Apply torques to joints
        let mut joint_ids: Vec<String> = self.world.joint_ids();
        joint_ids.sort();
        for (i, jid) in joint_ids.iter().enumerate() {
            self.world.apply_joint_torque(jid, actions[i]);
        }

        // Step physics
        self.world.try_step(dt)?;

        // Read back state
        let states = self.world.get_joint_states();
        let mut positions = Vec::with_capacity(self.nv);
        let mut velocities = Vec::with_capacity(self.nv);
        for jid in &joint_ids {
            if let Some(s) = states.get(jid) {
                positions.push(s.position);
                velocities.push(s.velocity);
            }
        }

        Ok(StepResult {
            joint_positions: positions,
            joint_velocities: velocities,
            done: false,
        })
    }

    /// Observe the current simulation state without stepping.
    pub fn observe(&self) -> RawState {
        let states = self.world.get_joint_states();
        let mut joint_ids: Vec<String> = self.world.joint_ids();
        joint_ids.sort();

        let mut positions = Vec::with_capacity(self.nv);
        let mut velocities = Vec::with_capacity(self.nv);
        for jid in &joint_ids {
            if let Some(s) = states.get(jid) {
                positions.push(s.position);
                velocities.push(s.velocity);
            }
        }

        RawState {
            joint_positions: positions,
            joint_velocities: velocities,
        }
    }

    /// Body-pair impulses during the last successful step, cleared on reset.
    pub fn pair_impulses(&self) -> &[PairImpulse] {
        self.world.pair_impulses()
    }

    /// Reset the simulation to its initial state.
    pub fn reset(&mut self) -> Result<(), SimError> {
        self.world = PhysicsWorld::from_document_with_contacts(&self.doc, &self.pairs)?;
        Ok(())
    }

    /// Get the number of action dimensions (joint DOFs).
    pub fn action_dim(&self) -> usize {
        self.nv
    }

    /// Get the sorted list of joint IDs.
    pub fn joint_ids(&self) -> Vec<String> {
        let mut ids = self.world.joint_ids();
        ids.sort();
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use vcad_ir::{CsgOp, Instance, Joint, JointKind, Node, PartDef, Vec3};

    fn test_document() -> Document {
        let mut doc = Document::new();

        doc.nodes.insert(
            1,
            Node {
                id: 1,
                name: Some("base_geom".into()),
                op: CsgOp::Cube {
                    size: Vec3::new(100.0, 100.0, 50.0),
                },
            },
        );
        doc.nodes.insert(
            2,
            Node {
                id: 2,
                name: Some("arm_geom".into()),
                op: CsgOp::Cube {
                    size: Vec3::new(20.0, 20.0, 100.0),
                },
            },
        );

        let mut part_defs = HashMap::new();
        part_defs.insert(
            "base".into(),
            PartDef {
                id: "base".into(),
                name: Some("Base".into()),
                root: 1,
                default_material: None,
                inertial: None,
                colliders: None,
            },
        );
        part_defs.insert(
            "arm".into(),
            PartDef {
                id: "arm".into(),
                name: Some("Arm".into()),
                root: 2,
                default_material: None,
                inertial: None,
                colliders: None,
            },
        );
        doc.part_defs = Some(part_defs);

        doc.instances = Some(vec![
            Instance {
                id: "base_inst".into(),
                part_def_id: "base".into(),
                name: Some("Base".into()),
                tags: Vec::new(),
                transform: None,
                material: None,
                explode: None,
            },
            Instance {
                id: "arm_inst".into(),
                part_def_id: "arm".into(),
                name: Some("Arm".into()),
                tags: Vec::new(),
                transform: None,
                material: None,
                explode: None,
            },
        ]);

        doc.joints = Some(vec![Joint {
            id: "shoulder".into(),
            name: Some("Shoulder".into()),
            parent_instance_id: Some("base_inst".into()),
            child_instance_id: "arm_inst".into(),
            parent_anchor: Vec3::new(0.0, 0.0, 25.0),
            child_anchor: Vec3::new(0.0, 0.0, -50.0),
            kind: JointKind::Revolute {
                axis: Vec3::new(0.0, 1.0, 0.0),
                limits: Some((-90.0, 90.0)),
                effort_limit: None,
                velocity_limit: None,
            },
            state: 0.0,
            coupling: None,
            dynamics: None,
            passive: false,
        }]);

        doc.ground_instance_id = Some("base_inst".into());
        doc
    }

    #[test]
    fn reset_rebuilds_pairs_and_clears_previous_impulses() {
        let mut doc = test_document();
        doc.nodes.get_mut(&2).unwrap().op = CsgOp::Sphere {
            radius: 5.,
            segments: 24,
        };
        let joint = &mut doc.joints.as_mut().unwrap()[0];
        joint.parent_anchor = Vec3::new(50., 50., 55.);
        joint.child_anchor = Vec3::new(0., 0., 0.);
        joint.kind = JointKind::Slider {
            axis: Vec3::new(0., 0., 1.),
            limits: None,
            effort_limit: None,
            velocity_limit: None,
        };
        let pairs = [ContactPair {
            a: "arm_inst".into(),
            b: "base_inst".into(),
            restitution: 0.,
            rest_speed: 0.,
        }];
        let mut sim = SimPipeline::from_document_with_contacts(&doc, &pairs).unwrap();
        sim.step(&[0.], 0.001).unwrap();
        let before = sim.pair_impulses().to_vec();
        assert_eq!(before.len(), 1);
        sim.reset().unwrap();
        assert!(sim.pair_impulses().is_empty());
        sim.step(&[0.], 0.001).unwrap();
        assert_eq!(sim.pair_impulses(), before);
    }

    #[test]
    fn test_sim_pipeline_from_document() {
        let doc = test_document();
        let pipeline = SimPipeline::from_document(&doc).unwrap();
        assert_eq!(pipeline.action_dim(), 1);
        assert_eq!(pipeline.joint_ids(), vec!["shoulder"]);
    }

    #[test]
    fn test_sim_pipeline_step() {
        let doc = test_document();
        let mut pipeline = SimPipeline::from_document(&doc).unwrap();

        // Step with zero torque
        let result = pipeline.step(&[0.0], 1.0 / 240.0).unwrap();
        assert_eq!(result.joint_positions.len(), 1);
        assert_eq!(result.joint_velocities.len(), 1);
        assert!(!result.done);
    }

    #[test]
    fn test_sim_pipeline_observe() {
        let doc = test_document();
        let pipeline = SimPipeline::from_document(&doc).unwrap();

        let obs = pipeline.observe();
        assert_eq!(obs.joint_positions.len(), 1);
        assert_eq!(obs.joint_velocities.len(), 1);
    }

    #[test]
    fn gpu_batch_cannot_silently_discard_authored_dynamics() {
        let mut doc = test_document();
        doc.joints.as_mut().unwrap()[0].dynamics = Some(vcad_ir::JointDynamics {
            dry_friction: 0.01,
            ..Default::default()
        });
        assert!(matches!(
            crate::BatchSimPipeline::from_document(&doc, 1, 0.001),
            Err(SimError::Gpu(msg)) if msg.contains("shoulder") && msg.contains("CPU")
        ));
    }

    #[test]
    fn reset_restores_document_dynamics() {
        let mut doc = test_document();
        doc.joints.as_mut().unwrap()[0].dynamics = Some(vcad_ir::JointDynamics {
            rest_position: 30.,
            stiffness: 0.1,
            ..Default::default()
        });
        let mut pipeline = SimPipeline::from_document(&doc).unwrap();
        let first = pipeline.step(&[0.], 0.001).unwrap();
        assert!(first.joint_velocities[0] > 0.);
        pipeline.step(&[1.], 0.001).unwrap();
        pipeline.reset().unwrap();
        let replay = pipeline.step(&[0.], 0.001).unwrap();
        assert_eq!(replay.joint_positions, first.joint_positions);
        assert_eq!(replay.joint_velocities, first.joint_velocities);
    }

    #[test]
    fn test_sim_pipeline_reset() {
        let doc = test_document();
        let mut pipeline = SimPipeline::from_document(&doc).unwrap();

        // Step to change state
        pipeline.step(&[10.0], 1.0 / 60.0).unwrap();
        let _obs_after_step = pipeline.observe();

        // Reset
        pipeline.reset().unwrap();
        let obs_after_reset = pipeline.observe();

        // After reset, position should be back to initial (0)
        assert!((obs_after_reset.joint_positions[0]).abs() < 1e-6);
    }

    #[test]
    fn rejected_step_propagates_the_physics_error() {
        let mut pipeline = SimPipeline::from_document(&test_document()).unwrap();
        let before = pipeline.observe();
        let result = pipeline.step(&[1.0], f32::NAN);
        assert!(matches!(result, Err(SimError::Physics(_))));
        assert_eq!(pipeline.observe().joint_positions, before.joint_positions);
    }

    #[test]
    fn test_sim_pipeline_action_mismatch() {
        let doc = test_document();
        let mut pipeline = SimPipeline::from_document(&doc).unwrap();

        // Wrong number of actions
        let result = pipeline.step(&[0.0, 0.0], 1.0 / 60.0);
        assert!(result.is_err());
    }
}
