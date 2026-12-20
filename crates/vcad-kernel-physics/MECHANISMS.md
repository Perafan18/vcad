# Hand-cranked mechanisms in the CPU solver

The [two-gear fixture](tests/mechanism.rs) has 20 and 40 teeth at 45 mm center distance. Only the crank needs a motor. Its follower has a `JointCoupling` with ratio −0.5 and a phase offset of 355.5°. At 30 rpm input the steady output should be −15 rpm. Driving the wheel instead will turn the crank.

Run the fixtures from the workspace root with the pinned dependencies.

```sh
cargo test --locked -p vcad-kernel-physics --test mechanism
cargo test --locked -p vcad-kernel-physics --test contact_observation
```

## A brake on the wheel

Use the joint IDs and the document from the two-gear fixture.

```rust
use vcad_kernel_physics::{JointDynamics, PhysicsError, PhysicsWorld};

fn brake_test(doc: &vcad_ir::Document) -> Result<(), PhysicsError> {
    let mut world = PhysicsWorld::from_document(doc)?;
    world.set_gravity(0., 0., 0.);
    world.set_joint_dynamics("wheel", JointDynamics {
        dry_friction: 0.02, // N·m at the output
        ..Default::default()
    })?;

    world.apply_joint_torque("crank", 0.009);
    for _ in 0..50 { world.try_step(0.001)?; }
    assert!(world.get_joint_states()["crank"].velocity.abs() < 1e-7);

    world.apply_joint_torque("crank", 0.011);
    world.try_step(0.001)?;
    assert!(world.get_joint_states()["crank"].velocity > 0.);
    Ok(())
}
```

The wheel can oppose 0.02 N·m. At the crank that is 0.01 N·m. A locked output imposes a hard stop. A friction brake can slip when the crank builds up speed across a gap. Use torque control to test breakaway. The effort in `JointState` reports the actuator command after saturation, excluding passive and constraint reactions.

## Configuration

Store passive settings in the optional `dynamics` object on each revolute or slider joint. For example, these fields on a revolute driver start the axis at 0° with a preloaded spring.

```json
{
  "state": 0,
  "dynamics": {
    "restPosition": 90,
    "stiffness": 0.001,
    "damping": 0.00013,
    "dryFriction": 0.0001
  }
}
```

Each omitted setting defaults to zero. A follower can also declare `"backlash": 0.5` inside its dynamics. The CPU resolves coupling phases before applying the settings. The rest position defines the zero of the spring, independently of the initial pose. There is no implicit motor. Invalid coefficients, non-scalar axes and play on an uncoupled joint fail at world construction.

For persistent Rust edits assign `joint.dynamics = Some(settings)` before saving the document. Both JSON and native CRDT snapshots preserve authored values. A new CPU world, a gym reset and a single-pipeline reset all read the same settings. A call to `world.set_joint_dynamics(id, settings)` overrides just that world and leaves the source document unchanged. Resetting discards that override.

Use JSON or a native snapshot for round trips. The compact VCode and Loon exporters do not encode these settings. GPU batches reject a document containing `dynamics` because they cannot apply the CPU constraints. Older files with no such field remain unchanged. Rust joint literals use `dynamics: None` for the legacy behavior.

| Setting | Revolute | Slider |
| --- | --- | --- |
| Rest position | degrees | mm |
| Stiffness | N·m/rad | N/m |
| Damping | N·m·s/rad | N·s/m |
| Dry friction | N·m | N |
| Backlash | total follower degrees | total follower mm |

Backlash is centered on the nominal phase. A 2° setting allows ±1° at the follower, or ±2° at the crank for this pair. It is independent of tooth profile clearance in the CAD geometry. The spring acts against a joint's rest position. Set that position to the initial phase for an unloaded start.

When tightening backlash, first bring the pair inside the new clearance. For example, a wheel 0.3° off center fits a total play of 1° but falls outside a total play of 0.4°. In the latter case `set_joint_dynamics` rejects the whole edit and leaves the existing settings and pose intact. This avoids turning an editing correction into a velocity impulse.

For slip against the ground plane, enable ground contact and call `set_instance_ground_friction(instance_id, Some(mu))`. This dimensionless coefficient overrides only friction against the plane. Restitution and other properties come from the body's phyz material or the scene default. Pass `None` to resume inheriting friction too.

## Rejected steps

Use `try_step(dt)` to check each CPU step. The timestep must be finite and positive. A failed mechanism solve (for example, singular inertia or joint bounds that fail to converge) returns an error and restores the pre-step state and contact readings. Correct the model or input before retrying. The existing `step(dt)` method reports errors on stderr. The CPU pipeline and CLI propagate the error. In the gym, `step_full` ends the episode and records the reason in `info.termination_reason`.

## Solver scope

- Provide a directed acyclic graph of coupled scalar joints. The initial state follows the driver through each ratio and offset. Missing or non-scalar endpoints, cycles and out-of-range initial phases are errors.
- After the free and ground-contact step, project velocities through the articulated mass matrix. For a single mesh the row is `J = [-ratio, 1]`. Each impulse affects both axes and their moving parents. Springs use backward Euler. Stops, free play and Coulomb friction use a bounded iterative solve.
- Use positive inertias and a short timestep. Halve the timestep to check impact and slip estimates. This dense solve targets small mechanisms. Ground contacts and joint constraints are split, so a contact load and a joint stop in the same step are approximate.
- This covers rigid links on the CPU. It does not simulate individual tooth impacts, body-to-body friction, deformable solids or wear. GPU batches and the differentiable rollout do not apply these extra rows. There are no new desktop controls or MCP settings.
