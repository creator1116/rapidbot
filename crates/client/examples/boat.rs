//! Mounts a boat and paddles it across a channel, for the live boat pass.
//!
//!     cargo run --release -p rapidbot-client --example boat -- localhost:25599 Digger 4 113 0 14
//!
//! Arguments: address, name, the boat's summon x y z, and the goal x. The
//! channel runs along x with the boat in it and a walkable strip at the
//! boat's z + 2.5; the bot walks to a launch point on that strip, mounts
//! the boat, and paddles to the goal x, steering with the paddle keys. The
//! paddle states go out every tick from the ride loop (`PaddleBoat`), the
//! boat follows this client's simulation, and its positions ride out as
//! `MoveVehicle`.
//!
//! Use on a local or explicitly authorized server.

use rapidbot_client::controller::angles_to;
use rapidbot_client::math::Vec3;
use rapidbot_client::nav::Walker;
use rapidbot_client::{Account, ClientConfig, Controller, TickContext};
use rapidbot_physics::Keys;

#[allow(clippy::large_enum_variant)]
enum Phase {
    /// Walk to the launch point on the strip beside the channel.
    Walk(Walker),
    /// Aim at the boat and press use until the mount takes.
    Mount { wait: u64 },
    /// Mounted: paddle to the goal x, steering with the paddle keys.
    Paddle,
}

struct Ride {
    phase: Phase,
    boat: Vec3,
    goal_x: f64,
}

impl Controller for Ride {
    fn tick(&mut self, ctx: &mut TickContext<'_>) {
        match &mut self.phase {
            Phase::Walk(walker) => {
                if walker.arrived() {
                    tracing::info!(pos = ?ctx.player.pos, "at the launch point, mounting");
                    self.phase = Phase::Mount { wait: 0 };
                } else {
                    walker.tick(ctx);
                }
            }
            Phase::Mount { wait } => {
                *wait += 1;
                // The boat settles lower than the summon point and the water
                // drifts it along the channel; take the nearest boat wherever
                // it is and aim at where it actually is.
                let Some(boat) = ctx
                    .entities
                    .iter()
                    .find(|entity| entity.info().is("AbstractBoat"))
                else {
                    if *wait == 1 {
                        tracing::warn!("no boat tracked yet");
                    }
                    return;
                };
                // Mounted: the player rides at the boat, well inside a block
                // of it. `canAddPassenger` refuses while the boat's eye dips
                // into the water and it bobs across that line, so a person
                // presses again whenever a press is refused.
                let mounted = boat
                    .pos
                    .subtract(ctx.player.pos.x, ctx.player.pos.y, ctx.player.pos.z)
                    .length_sqr()
                    < 1.0;
                if mounted {
                    tracing::info!(pos = ?boat.pos, "mounted the boat");
                    self.phase = Phase::Paddle;
                    return;
                }
                let aim = Vec3::new(boat.pos.x, boat.pos.y + 0.3, boat.pos.z);
                ctx.aim_at(aim, 3.0);
                if ctx.target.as_ref().is_some_and(|hit| hit.id == boat.id) && *wait % 15 == 0 {
                    // `click_use` only uses blocks; mounting needs the full
                    // use button, whose press runs the entity interact.
                    ctx.hold_use(true);
                    tracing::info!("pressed use on the boat to mount");
                } else {
                    ctx.hold_use(false);
                }
            }
            Phase::Paddle => {
                // While mounted the player rides at the boat, well inside a
                // block of it (the game loop snaps the tracked boat to the
                // client's simulation every tick).
                let Some(vehicle) = ctx.entities.iter().find(|entity| {
                    entity.info().is("AbstractBoat")
                        && entity
                            .pos
                            .subtract(ctx.player.pos.x, ctx.player.pos.y, ctx.player.pos.z)
                            .length_sqr()
                            < 2.25
                }) else {
                    // Dismounted somehow: go back to mounting.
                    tracing::warn!("lost the boat; mounting again");
                    self.phase = Phase::Mount { wait: 0 };
                    return;
                };
                let vehicle_pos = vehicle.pos;
                let vehicle_rot = vehicle.y_rot;
                if ctx.tick.is_multiple_of(40) {
                    tracing::info!(
                        x = vehicle_pos.x,
                        y = vehicle_pos.y,
                        z = vehicle_pos.z,
                        y_rot = vehicle_rot,
                        "paddle"
                    );
                }
                if vehicle_pos.x >= self.goal_x - 0.5 {
                    ctx.set_keys(Keys::default());
                    if ctx.tick.is_multiple_of(40) {
                        tracing::info!(pos = ?vehicle_pos, "at the goal: paddles up");
                    }
                    return;
                }
                // Steer the boat at the channel's centre line toward the
                // goal: the left key turns the yaw down, the right key up
                // (`AbstractBoat.controlBoat`'s delta rotation signs).
                let (yaw, _) = angles_to(
                    vehicle_pos,
                    Vec3::new(self.goal_x, vehicle_pos.y, self.boat.z),
                );
                let err = rapidbot_physics::math::wrap_degrees(yaw - vehicle_rot);
                let mut keys = Keys::default();
                if err > 8.0 {
                    keys.right = true;
                } else if err < -8.0 {
                    keys.left = true;
                } else {
                    keys.forward = true;
                }
                ctx.set_keys(keys);
            }
        }
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let mut args = std::env::args().skip(1);
    let address = args.next().unwrap_or_else(|| "localhost".into());
    let name = args.next().unwrap_or_else(|| "Digger".into());
    let boat_x = args
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(4.0);
    let boat_y = args
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(113.0);
    let boat_z = args
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(0.0);
    let goal_x = args
        .next()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(14.0);
    tracing::info!(boat_x, boat_y, boat_z, goal_x, "boat pass");
    let controller = Ride {
        phase: Phase::Walk({
            let mut walker = Walker::new(1);
            // The launch: wading at the channel's west edge, within the
            // 3-block entity interaction reach of the boat.
            walker.go_to(Vec3::new(boat_x - 1.0, boat_y - 1.0, boat_z + 2.5));
            walker
        }),
        boat: Vec3::new(boat_x, boat_y, boat_z),
        goal_x,
    };
    let mut config = ClientConfig::new(address, Account::Offline { name });
    config.mouse.sensitivity = 1.0;
    let reason = rapidbot_client::run_with(config, controller).await;
    tracing::warn!("connection ended: {reason}");
}
