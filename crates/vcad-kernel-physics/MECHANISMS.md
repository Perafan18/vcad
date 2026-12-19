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
    for _ in 0..50 { world.step(0.001); }
    assert!(world.get_joint_states()["crank"].velocity.abs() < 1e-7);

    world.apply_joint_torque("crank", 0.011);
    world.step(0.001);
    assert!(world.get_joint_states()["crank"].velocity > 0.);
    Ok(())
}
```

The wheel can oppose 0.02 N·m. At the crank that is 0.01 N·m. A locked output imposes a hard stop. A friction brake can slip when the crank builds up speed across a gap. Use torque control to test breakaway. The effort in `JointState` reports the actuator command after saturation, excluding passive and constraint reactions.

## Configuration

`set_joint_dynamics` replaces the settings for one scalar axis. These settings live in the CPU world. Apply them again after constructing a new world. The coupling itself comes from the document.

| Setting | Revolute | Slider |
| --- | --- | --- |
| Rest position | degrees | mm |
| Stiffness | N·m/rad | N/m |
| Damping | N·m·s/rad | N·s/m |
| Dry friction | N·m | N |
| Backlash | total follower degrees | total follower mm |

Backlash is centered on the nominal phase. A 2° setting allows ±1° at the follower, or ±2° at the crank for this pair. It is independent of tooth profile clearance in the CAD geometry. The spring acts against a joint's rest position. Set that position to the initial phase for an unloaded start.

For slip against the ground plane, enable ground contact and call `set_instance_ground_friction(instance_id, Some(mu))`. Pass `None` to restore the ground default. This coefficient is dimensionless.

## Solver scope

- Provide a directed acyclic graph of coupled scalar joints. The initial state follows the driver through each ratio and offset. Missing or non-scalar endpoints, cycles and out-of-range initial phases are errors.
- After the free and ground-contact step, project velocities through the articulated mass matrix. For a single mesh the row is `J = [-ratio, 1]`. Each impulse affects both axes and their moving parents. Springs use backward Euler. Stops, free play and Coulomb friction use a bounded iterative solve.
- Use positive inertias and a short timestep. Halve the timestep to check impact and slip estimates. This dense solve targets small mechanisms. Ground contacts and joint constraints are split, so a contact load and a joint stop in the same step are approximate.
- This covers rigid links on the CPU. It does not simulate individual tooth impacts, body-to-body friction, deformable solids or wear. GPU batches and the differentiable rollout do not apply these extra rows. There are no new desktop controls or MCP settings.
