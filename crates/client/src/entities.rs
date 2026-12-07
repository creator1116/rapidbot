//! Other entities, as the client sees them: where they are drawn (the
//! server's positions arrive every few ticks and the client glides between
//! them), how big they are, and whether the crosshair can land on them.
//!
//! Positions follow `VecDeltaCodec`: relative moves are 1/4096-block steps
//! from the entity's last base position.

use std::collections::{HashMap, VecDeque};

use rapidbot_buf::{BoundedString, ByteArray, Decode, DecodeError, VarInt};
use rapidbot_physics::math::{self, Vec3};
use rapidbot_protocol::packets::login::ProfileProperty;
use rapidbot_protocol::packets::play::{LpVec3, PositionMoveRotation};
use rapidbot_world::item::ItemStack;
use rapidbot_world::registry::{EntityKind, Interpolation};
use rapidbot_world::tags::Tags;
use rapidbot_world::{Aabb, Registry};
use uuid::Uuid;

/// `Pose` IDs.
pub mod pose {
    pub const STANDING: i32 = 0;
    pub const FALL_FLYING: i32 = 1;
    pub const SLEEPING: i32 = 2;
    pub const SWIMMING: i32 = 3;
    pub const SPIN_ATTACK: i32 = 4;
    pub const CROUCHING: i32 = 5;
    pub const LONG_JUMPING: i32 = 6;
    pub const DYING: i32 = 7;
    pub const SITTING: i32 = 10;
    pub const EMERGING: i32 = 13;
    pub const DIGGING: i32 = 14;
}

/// Default radius used for [`crate::controller::TickContext::players`].
pub const NEARBY_PLAYER_RADIUS: f64 = 32.0;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct PosRot {
    pos: Vec3,
    y_rot: f32,
    x_rot: f32,
}

#[derive(Debug, Clone, Copy)]
struct Step {
    at: PosRot,
    tick_offset: i32,
}

/// `PositionPath`.
#[derive(Debug, Clone, PartialEq)]
pub enum PositionPath {
    Linear(Vec3),
    /// Positions with the ticks each takes to reach from the one before.
    Stepped(Vec<(Vec3, i32)>),
}

impl PositionPath {
    fn end(&self) -> Vec3 {
        match self {
            PositionPath::Linear(pos) => *pos,
            PositionPath::Stepped(steps) => steps.last().map(|s| s.0).unwrap_or_default(),
        }
    }

    /// `PositionPath.STREAM_CODEC`.
    fn decode(buf: &mut &[u8]) -> Result<Self, DecodeError> {
        let vec3 = |buf: &mut &[u8]| -> Result<Vec3, DecodeError> {
            Ok(Vec3::new(
                f64::decode(buf)?,
                f64::decode(buf)?,
                f64::decode(buf)?,
            ))
        };
        // ByIdMap with OutOfBoundsStrategy.ZERO.
        if VarInt::decode(buf)?.0 != 1 {
            return Ok(PositionPath::Linear(vec3(buf)?));
        }
        let count = VarInt::decode(buf)?.0;
        let mut steps = Vec::new();
        for _ in 0..count {
            let pos = vec3(buf)?;
            steps.push((pos, VarInt::decode(buf)?.0));
        }
        if steps.is_empty() {
            return Err(DecodeError::Custom("empty stepped path".into()));
        }
        Ok(PositionPath::Stepped(steps))
    }
}

/// `DragonFlightHistory`: the last 64 `(y, yRot)` samples of a dragon, used
/// to place its parts.
#[derive(Debug, Clone)]
struct DragonFlight {
    samples: [(f64, f32); 64],
    head: i32,
}

impl Default for DragonFlight {
    fn default() -> Self {
        Self {
            samples: [(0.0, 0.0); 64],
            head: -1,
        }
    }
}

impl DragonFlight {
    /// `DragonFlightHistory.record`: the first sample fills the buffer.
    fn record(&mut self, y: f64, y_rot: f32) {
        if self.head < 0 {
            self.samples = [(y, y_rot); 64];
        }
        self.head = (self.head + 1) & 63;
        self.samples[self.head as usize] = (y, y_rot);
    }

    /// `DragonFlightHistory.get`: the sample from `delay` ticks ago.
    fn get(&self, delay: i32) -> (f64, f32) {
        self.samples[((self.head - delay) & 63) as usize]
    }
}

/// One `EnderDragonPart`: a hit box parented to a dragon. The server never
/// sends these; the client creates them from the dragon and positions them
/// each tick, and `Level.getEntities` appends them for picking.
#[derive(Debug, Clone)]
pub struct DragonPart {
    pub id: i32,
    pub parent: i32,
    /// `head`, `neck`, `body`, `tail`, or `wing`.
    pub name: &'static str,
    /// `EnderDragonPart.getDimensions`: width and height.
    size: (f32, f32),
    pub pos: Vec3,
}

/// `EnderDragon`'s parts, in `getSubEntities` order: id offset, name and size
/// (`EnderDragon`'s constructor).
const DRAGON_PART_LAYOUT: [(i32, &str, f32, f32); 8] = [
    (1, "head", 1.0, 1.0),
    (2, "neck", 3.0, 3.0),
    (3, "body", 5.0, 3.0),
    (4, "tail", 2.0, 2.0),
    (5, "tail", 2.0, 2.0),
    (6, "tail", 2.0, 2.0),
    (7, "wing", 4.0, 2.0),
    (8, "wing", 4.0, 2.0),
];

impl DragonPart {
    /// `EnderDragonPart.getBoundingBox`: width and height, feet at `pos.y`.
    pub fn bounding_box(&self) -> ([f64; 3], [f64; 3]) {
        let w = self.size.0 as f64 / 2.0;
        let h = self.size.1 as f64;
        (
            [self.pos.x - w, self.pos.y, self.pos.z - w],
            [self.pos.x + w, self.pos.y + h, self.pos.z + w],
        )
    }
}

/// `EnderDragon.aiStep`'s part placement, client side: the flight history and
/// `yRot` decide where each part goes. `yRotA` is only advanced in the
/// server-side branch of `aiStep`, so it is zero here, and the client stays in
/// the holding-pattern phase (`isSitting` false), which makes the head offset
/// the height difference from the history.
fn dragon_part_positions(pos: Vec3, y_rot: f32, flight: &DragonFlight) -> [Vec3; 8] {
    let deg = std::f64::consts::PI / 180.0;
    let tilt = ((flight.get(5).0 - flight.get(10).0) * 10.0 * deg) as f32;
    let cc_tilt = math::cos(tilt as f64);
    let ss_tilt = math::sin(tilt as f64);
    let rot1 = (y_rot as f64 * deg) as f32;
    let ss1 = math::sin(rot1 as f64);
    let cc1 = math::cos(rot1 as f64);
    let at =
        |x: f32, y: f32, z: f32| Vec3::new(pos.x + x as f64, pos.y + y as f64, pos.z + z as f64);
    let body = at(ss1 * 0.5, 0.0, -cc1 * 0.5);
    let wing1 = at(cc1 * 4.5, 2.0, ss1 * 4.5);
    let wing2 = at(cc1 * -4.5, 2.0, ss1 * -4.5);

    let ss2 = math::sin(y_rot as f64 * deg);
    let cc2 = math::cos(y_rot as f64 * deg);
    let head_offset = (flight.get(5).0 - flight.get(0).0) as f32;
    let head = at(
        ss2 * 6.5 * cc_tilt,
        head_offset + ss_tilt * 6.5,
        -cc2 * 6.5 * cc_tilt,
    );
    let neck = at(
        ss2 * 5.5 * cc_tilt,
        head_offset + ss_tilt * 5.5,
        -cc2 * 5.5 * cc_tilt,
    );

    let (p1_y, p1_rot) = flight.get(5);
    let mut tails = [Vec3::ZERO; 3];
    for (i, tail) in tails.iter_mut().enumerate() {
        let (p0_y, p0_rot) = flight.get(12 + i as i32 * 2);
        let rot =
            (y_rot as f64 * deg) as f32 + (math::wrap_degrees(p0_rot - p1_rot) as f64 * deg) as f32;
        let ss = math::sin(rot as f64);
        let cc = math::cos(rot as f64);
        let dd = (i as f32 + 1.0) * 2.0;
        *tail = at(
            -(ss1 * 1.5 + ss * dd) * cc_tilt,
            (p0_y - p1_y) as f32 - (dd + 1.5) * ss_tilt + 1.5,
            (cc1 * 1.5 + cc * dd) * cc_tilt,
        );
    }

    [head, neck, body, tails[0], tails[1], tails[2], wing1, wing2]
}

/// `SteppedInterpolationHandler.InterpolationData`.
#[derive(Debug, Clone)]
struct Stepped {
    target: PosRot,
    remaining_steps: VecDeque<Step>,
    last_step: PosRot,
    current_step_ticks: f32,
    remaining_ticks: f32,
    speed: f32,
}

impl Default for Stepped {
    fn default() -> Self {
        Self {
            target: PosRot::default(),
            remaining_steps: VecDeque::new(),
            last_step: PosRot::default(),
            current_step_ticks: 0.0,
            remaining_ticks: 0.0,
            speed: 1.0,
        }
    }
}

fn lerp_vec(from: Vec3, to: Vec3, a: f64) -> Vec3 {
    // Vec3.lerp: Mth.lerp(a, from, to) per axis.
    Vec3::new(
        from.x + a * (to.x - from.x),
        from.y + a * (to.y - from.y),
        from.z + a * (to.z - from.z),
    )
}

/// `Mth.rotLerp(float, float, float)`.
fn rot_lerp(a: f32, from: f32, to: f32) -> f32 {
    from + a * math::wrap_degrees(to - from)
}

impl Stepped {
    fn add_step(&mut self, pos: Vec3, y_rot: f32, x_rot: f32, tick_offset: i32) {
        self.remaining_steps.push_back(Step {
            at: PosRot { pos, y_rot, x_rot },
            tick_offset,
        });
        self.remaining_ticks += tick_offset as f32;
    }

    /// `addSteps`.
    fn add_steps(&mut self, path: &PositionPath, y_rot: f32, x_rot: f32, interval: i32) {
        match path {
            PositionPath::Linear(pos) => self.add_step(*pos, y_rot, x_rot, interval),
            PositionPath::Stepped(steps) => {
                if y_rot == self.target.y_rot && x_rot == self.target.x_rot {
                    for (pos, ticks) in steps {
                        self.add_step(*pos, y_rot, x_rot, *ticks);
                    }
                    return;
                }
                let total: i32 = steps.iter().map(|s| s.1).sum();
                let mut offset = 0;
                for (pos, ticks) in steps {
                    offset += ticks;
                    let a = offset as f32 / total as f32;
                    let y = rot_lerp(a, self.target.y_rot, y_rot);
                    let x = math::lerp_f32(a, self.target.x_rot, x_rot);
                    self.add_step(*pos, y, x, *ticks);
                }
            }
        }
    }

    /// `getNewPositionAndRotation`.
    fn next(&mut self) -> PosRot {
        while let Some(step) = self.remaining_steps.front().copied() {
            let offset = step.tick_offset;
            if self.current_step_ticks < offset as f32 {
                let a = self.current_step_ticks / offset as f32;
                return PosRot {
                    pos: lerp_vec(self.last_step.pos, step.at.pos, a as f64),
                    y_rot: rot_lerp(a, self.last_step.y_rot, step.at.y_rot),
                    x_rot: math::lerp_f32(a, self.last_step.x_rot, step.at.x_rot),
                };
            }
            self.current_step_ticks -= offset as f32;
            self.last_step = step.at;
            self.remaining_steps.pop_front();
        }
        self.target
    }

    /// `advance`: `ticks` is `level.getRelativeTickSpeed()`.
    fn advance(&mut self, interval: i32, ticks: f32) {
        let mut ticks = ticks;
        let target_speed = (self.remaining_ticks / interval as f32).max(1.0);
        self.speed = math::lerp_f32(1.0 / interval as f32, self.speed, target_speed);
        if ticks * self.speed < self.remaining_ticks {
            ticks *= self.speed;
        } else {
            ticks = self.remaining_ticks;
            self.speed = 1.0;
        }
        self.current_step_ticks += ticks;
        self.remaining_ticks -= ticks;
    }

    fn reset(&mut self) {
        self.remaining_steps.clear();
        self.remaining_ticks = 0.0;
        self.speed = 1.0;
    }
}

#[derive(Debug, Clone)]
pub struct Entity {
    pub id: i32,
    pub uuid: Uuid,
    /// Registry name, e.g. `minecraft:player`.
    pub kind: &'static str,
    /// The order the client learned of this entity, which is the order it
    /// sits in vanilla's entity section and so decides a crosshair tie.
    spawn_order: u64,
    type_id: usize,
    /// Where the client has it this tick: the server's position reaches
    /// here a few ticks late, through the interpolation.
    pub pos: Vec3,
    pub y_rot: f32,
    pub x_rot: f32,
    /// `Entity.onGround`, as last reported by a movement packet.
    pub on_ground: bool,
    /// `VecDeltaCodec` base: the last position the server sent.
    base: Vec3,
    stepped: Stepped,
    /// `LinearInterpolationHandler`: target and steps left.
    linear: (PosRot, u32),
    /// Shared flags (`DATA_SHARED_FLAGS_ID`): 1 on fire, 2 sneaking,
    /// 8 sprinting, 16 swimming, 32 invisible, 64 glowing, 128 gliding.
    pub flags: u8,
    /// A [`pose`] ID.
    pub pose: i32,
    /// Health of a living entity, once the server has sent it.
    pub health: Option<f32>,
    /// The `scale` attribute.
    pub scale: f32,
    /// `AgeableMob.DATA_BABY_ID` (also used by zombies and zoglins).
    baby: bool,
    /// `AbstractCubeMob.ID_SIZE`.
    cube_mob_size: i32,
    /// `Pufferfish.PUFF_STATE`.
    puff_state: i32,
    /// `Salmon.DATA_TYPE`: small, medium, or large.
    salmon_size: i32,
    /// `Phantom.ID_SIZE`.
    phantom_size: i32,
    /// `Sniffer.DATA_STATE`.
    sniffer_state: i32,
    /// `Shulker.DATA_ATTACH_FACE_ID`: a `Direction` ordinal (DOWN is 0).
    shulker_attach_face: i32,
    /// `Shulker.DATA_PEEK_ID`.
    shulker_raw_peek: i8,
    /// `Shulker.currentPeekAmount`, eased toward the raw value each tick.
    shulker_peek: f32,
    /// `ArmorStand.DATA_CLIENT_FLAGS`.
    armor_stand_flags: u8,
    /// `AbstractArrow.IN_GROUND`.
    in_ground: bool,
    /// `Interaction.DATA_WIDTH_ID`.
    interaction_width: f32,
    /// `Interaction.DATA_HEIGHT_ID`.
    interaction_height: f32,
    /// `HangingEntity.DATA_DIRECTION`: a `Direction` ordinal.
    hanging_direction: Option<i32>,
    /// The block a hanging entity is attached to. `ClientboundAddEntityPacket`
    /// sends `BlockAttachedEntity.getPos()` for item frames and paintings,
    /// which is a block position rather than the entity's center.
    hanging_pos: Option<[i32; 3]>,
    /// A painting's `width` and `height` in blocks, from its variant.
    painting_size: Option<(i32, i32)>,
    /// The stack in an `ItemFrame`; a filled map makes its box larger.
    framed_item: Option<ItemStack>,
    /// `FireworkRocketEntity.DATA_ATTACHED_TO_TARGET`: the entity ID a
    /// rocket is riding. The rocket gives that entity a boost each tick
    /// while it is gliding.
    firework_attached_to: Option<i32>,
    /// `HappyGhast.STAYS_STILL`: the synced half of `isOnStillTimeout`,
    /// which makes a landed ghast solid.
    stays_still: bool,
    /// `DragonFlightHistory` of an `EnderDragon`, recorded each tick.
    flight: Option<Box<DragonFlight>>,
    /// `LivingEntity` equipment slots, from `ClientboundSetEquipmentPacket`.
    equipment: Equipment,
}

/// What another entity wears and holds (`ClientboundSetEquipmentPacket`).
/// Empty slots are the default.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Equipment {
    pub main_hand: Option<ItemStack>,
    pub off_hand: Option<ItemStack>,
    pub feet: Option<ItemStack>,
    pub legs: Option<ItemStack>,
    pub chest: Option<ItemStack>,
    pub head: Option<ItemStack>,
    pub body: Option<ItemStack>,
    pub saddle: Option<ItemStack>,
}

impl Equipment {
    fn slot_mut(&mut self, slot: rapidbot_world::item::EquipmentSlot) -> &mut Option<ItemStack> {
        use rapidbot_world::item::EquipmentSlot;
        match slot {
            EquipmentSlot::MainHand => &mut self.main_hand,
            EquipmentSlot::OffHand => &mut self.off_hand,
            EquipmentSlot::Feet => &mut self.feet,
            EquipmentSlot::Legs => &mut self.legs,
            EquipmentSlot::Chest => &mut self.chest,
            EquipmentSlot::Head => &mut self.head,
            EquipmentSlot::Body => &mut self.body,
            EquipmentSlot::Saddle => &mut self.saddle,
        }
    }
}

/// `Mth.unpackDegrees`.
fn unpack_degrees(b: i8) -> f32 {
    (b as i32 * 360) as f32 / 256.0
}

/// `Direction` steps: DOWN, UP, NORTH, SOUTH, WEST, EAST.
fn direction_vector(direction: i32) -> [f64; 3] {
    match direction {
        0 => [0.0, -1.0, 0.0],
        1 => [0.0, 1.0, 0.0],
        2 => [0.0, 0.0, -1.0],
        3 => [0.0, 0.0, 1.0],
        4 => [-1.0, 0.0, 0.0],
        _ => [1.0, 0.0, 0.0],
    }
}

/// `Direction.getCounterClockWise`, for the horizontal directions.
fn counter_clockwise(direction: i32) -> i32 {
    match direction {
        2 => 4,
        3 => 5,
        4 => 3,
        _ => 2,
    }
}

impl Entity {
    pub fn is_player(&self) -> bool {
        self.kind == "minecraft:player"
    }

    /// The entity classes whose `getControllingPassenger` returns a riding
    /// player. `isLocalInstanceAuthoritative` is true when the first
    /// passenger is the local player, so only these need client-side
    /// `MoveVehicle` packets.
    pub fn is_local_authoritative_vehicle(&self) -> bool {
        let info = self.info();
        [
            "AbstractBoat",
            "AbstractHorse",
            "AbstractNautilus",
            "Pig",
            "Strider",
            "HappyGhast",
        ]
        .iter()
        .any(|class| info.is(class))
    }

    /// The `minecraft:entity_type` registry ID.
    pub fn type_id(&self) -> u32 {
        self.type_id as u32
    }

    /// A bare tracked entity, for tests that need a real registry entry.
    #[cfg(test)]
    pub(crate) fn test_entity(id: i32, kind: &str, pos: Vec3) -> Entity {
        let registry = Registry::get();
        let type_id = registry
            .entity_types
            .iter()
            .position(|name| name == kind)
            .unwrap_or_else(|| panic!("unknown entity type {kind}"));
        Entity {
            id,
            uuid: Uuid::from_u128(id as u128),
            spawn_order: 0,
            kind: registry.entity_types[type_id].as_str(),
            type_id,
            pos,
            y_rot: 0.0,
            x_rot: 0.0,
            on_ground: false,
            base: pos,
            stepped: Stepped::default(),
            linear: (PosRot::default(), 0),
            flags: 0,
            pose: pose::STANDING,
            health: None,
            scale: 1.0,
            baby: false,
            cube_mob_size: 1,
            puff_state: 0,
            salmon_size: 1,
            phantom_size: 0,
            sniffer_state: 0,
            shulker_attach_face: 0,
            shulker_raw_peek: 0,
            shulker_peek: 0.0,
            armor_stand_flags: 0,
            in_ground: false,
            interaction_width: 1.0,
            interaction_height: 1.0,
            hanging_direction: None,
            hanging_pos: None,
            painting_size: None,
            framed_item: None,
            firework_attached_to: None,
            stays_still: false,
            flight: None,
            equipment: Equipment::default(),
        }
    }

    pub fn info(&self) -> &'static EntityKind {
        &Registry::get().entity_kinds[self.type_id]
    }

    pub fn is_living(&self) -> bool {
        self.info().living
    }

    /// Width and height (`Entity.getDimensions(pose)`). Babies and the
    /// entity-data sizes of cube mobs, pufferfish, salmon and phantoms come
    /// from the values the server sends. The `scale` attribute applies last,
    /// except while sleeping, where vanilla uses a fixed box.
    pub fn dimensions(&self) -> (f32, f32) {
        let info = self.info();
        if info.is("Interaction") {
            return (self.interaction_width, self.interaction_height);
        }
        if info.is("ItemFrame") {
            let size = if self.has_framed_map() { 1.0 } else { 0.75 };
            return (size, size);
        }
        let (width, height, _) = Registry::get().entity_dimensions[self.type_id];
        if !info.living {
            return (width, height);
        }
        // LivingEntity.getDimensions: SLEEPING_DIMENSIONS, a fixed size.
        if self.pose == pose::SLEEPING {
            return (0.2, 0.2);
        }
        let (width, height) = if info.is("Avatar") {
            // Avatar.POSES.
            match self.pose {
                pose::FALL_FLYING | pose::SWIMMING | pose::SPIN_ATTACK => (0.6, 0.6),
                pose::CROUCHING => (0.6, 1.5),
                pose::DYING => (0.2, 0.2),
                _ => (0.6, 1.8),
            }
        } else if info.is("ArmorStand") {
            if self.armor_stand_flags & 16 != 0 {
                return (0.0, 0.0);
            }
            if self.armor_stand_flags & 1 != 0 {
                (width * 0.5, height * 0.5)
            } else {
                (width, height)
            }
        } else {
            self.living_dimensions(info, width, height)
        };
        (width * self.scale, height * self.scale)
    }

    /// `LivingEntity.getDefaultDimensions`, including the overrides that
    /// depend on pose or entity data.
    fn living_dimensions(&self, info: &EntityKind, width: f32, height: f32) -> (f32, f32) {
        // Camel.getDefaultDimensions.
        if info.is("Camel") {
            return if self.pose == pose::SITTING {
                if self.baby {
                    (0.95, 0.425)
                } else {
                    (width, height - 1.43)
                }
            } else if self.baby {
                (0.95, 1.4)
            } else {
                (width, height)
            };
        }
        // Goat.getDefaultDimensions.
        if info.is("Goat") {
            let dimensions = if self.baby {
                (0.45, 0.65)
            } else {
                (width, height)
            };
            return if self.pose == pose::LONG_JUMPING {
                (dimensions.0 * 0.7, dimensions.1 * 0.7)
            } else {
                dimensions
            };
        }
        // Sniffer.getDefaultDimensions: digging lowers the box before the
        // age scale is applied.
        if info.is("Sniffer") && self.sniffer_state == 5 {
            let age_scale = if self.baby { 0.5 } else { 1.0 };
            return (width * age_scale, (height - 0.4) * age_scale);
        }
        // Pufferfish and salmon scale their normal box by the data value.
        if info.is("Pufferfish") {
            let scale = match self.puff_state {
                0 => 0.5,
                1 => 0.7,
                _ => 1.0,
            };
            return (width * scale, height * scale);
        }
        if info.is("Salmon") {
            let scale = match self.salmon_size {
                0 => 0.5,
                1 => 1.0,
                _ => 1.5,
            };
            return (width * scale, height * scale);
        }
        // Phantom.getDefaultDimensions.
        if info.is("Phantom") {
            let scale = 1.0 + 0.15 * self.phantom_size as f32;
            return (width * scale, height * scale);
        }
        // AbstractCubeMob ignores the age scale; its size is the data value.
        if info.is("AbstractCubeMob") {
            let size = self.cube_mob_size as f32;
            return (width * size, height * size);
        }
        // Shulker.getDefaultDimensions opens upward when attached to a
        // ceiling. Its actual bounding box is handled by makeBoundingBox.
        if info.is("Shulker") {
            return if self.shulker_attach_face == 0 && self.shulker_peek > 0.0 {
                (width, height * (1.0 + self.shulker_peek))
            } else {
                (width, height)
            };
        }
        if self.baby {
            return self
                .baby_dimensions(info, width, height)
                .unwrap_or((width * 0.5, height * 0.5));
        }
        // Warden.getDefaultDimensions while digging or emerging.
        if info.is("Warden") && (self.pose == pose::DIGGING || self.pose == pose::EMERGING) {
            return (width, 1.0);
        }
        (width, height)
    }

    /// Baby boxes that are not simply the adult box times 0.5.
    fn baby_dimensions(&self, info: &EntityKind, width: f32, height: f32) -> Option<(f32, f32)> {
        let dimensions = if info.is("AbstractCow") {
            (0.45, 0.7)
        } else if info.is("Horse") || info.is("SkeletonHorse") || info.is("ZombieHorse") {
            (width * 0.7, height * 0.7)
        } else if info.is("Armadillo") {
            (width * 0.6, height * 0.6)
        } else if info.is("Axolotl") {
            (0.375, 0.21)
        } else if info.is("Chicken") {
            (0.3, 0.4)
        } else if info.is("Dolphin") {
            (width * 0.65, height * 0.65)
        } else if info.is("Fox") {
            (width * 0.6, height * 0.6)
        } else if info.is("Cat") || info.is("Ocelot") {
            (0.3, 0.35)
        } else if info.is("HappyGhast") {
            (width * 0.2375, height * 0.2375)
        } else if info.is("Pig") {
            (0.45, 0.45)
        } else if info.is("PolarBear") {
            (0.7, 0.7)
        } else if info.is("Rabbit") {
            (0.24, 0.4)
        } else if info.is("Sheep") {
            (0.45, 0.65)
        } else if info.is("Squid") {
            (0.5, 0.5)
        } else if info.is("Strider") {
            (0.45, 0.85)
        } else if info.is("Turtle") {
            (width * 0.3, height * 0.3)
        } else if info.is("Wolf") {
            (0.3, 0.425)
        } else if info.is("Villager") || info.is("Zombie") || info.is("Piglin") {
            (0.49, 0.98)
        } else if info.is("Hoglin") || info.is("Zoglin") {
            (0.75, 0.85)
        } else {
            return None;
        };
        Some(dimensions)
    }

    /// The stack shown by an item frame, if any.
    pub fn framed_item(&self) -> Option<&ItemStack> {
        self.framed_item.as_ref()
    }

    fn has_framed_map(&self) -> bool {
        self.framed_item
            .as_ref()
            .is_some_and(|stack| stack.name() == "minecraft:filled_map")
    }

    /// `Entity.getEyeHeight`. The registry stores the standing adult eye
    /// height; scale it with the box for babies and entity-data sizes, and
    /// use the values vanilla sets for sleeping and player poses.
    fn eye_height(&self) -> f32 {
        let info = self.info();
        if info.living && self.pose == pose::SLEEPING {
            return 0.2;
        }
        if info.is("Avatar") {
            let eye = match self.pose {
                pose::FALL_FLYING | pose::SWIMMING | pose::SPIN_ATTACK => 0.4,
                pose::CROUCHING => 1.27,
                pose::DYING => return 1.62,
                _ => 1.62,
            };
            return eye * self.scale;
        }
        let (_, base_height, base_eye) = Registry::get().entity_dimensions[self.type_id];
        if !info.living || base_height <= 0.0 {
            return base_eye;
        }
        if info.is("ArmorStand") {
            if self.armor_stand_flags & 16 != 0 {
                return 0.0;
            }
            if self.armor_stand_flags & 1 != 0 {
                return 0.9875 * self.scale;
            }
        }
        if info.is("Camel") {
            let eye = match (self.baby, self.pose == pose::SITTING) {
                (true, true) => 0.41,
                (true, false) => 1.38,
                (false, true) => 0.845,
                (false, false) => 2.275,
            };
            return eye * self.scale;
        }
        if info.is("Sniffer") && self.sniffer_state == 5 {
            return 0.81 * if self.baby { 0.5 } else { 1.0 } * self.scale;
        }
        let baby_eye = if self.baby {
            if info.is("Armadillo") {
                Some(0.21875)
            } else if info.is("Axolotl") {
                Some(0.09375)
            } else if info.is("Cat") || info.is("Ocelot") {
                Some(0.34375)
            } else if info.is("Chicken") {
                Some(0.28125)
            } else if info.is("Cow") || info.is("MushroomCow") {
                Some(0.69)
            } else if info.is("AbstractCow") {
                Some(0.665)
            } else if info.is("Dolphin") {
                Some(0.09375)
            } else if info.is("Drowned") {
                Some(0.775)
            } else if info.is("Fox") {
                Some(0.34375)
            } else if info.is("Goat") {
                Some(0.59375)
            } else if info.is("HappyGhast") {
                Some(0.46875)
            } else if info.is("Hoglin") || info.is("Zoglin") {
                Some(0.625)
            } else if info.is("Husk") {
                Some(0.825)
            } else if info.is("Pig") {
                Some(0.40625)
            } else if info.is("Piglin") {
                Some(0.78)
            } else if info.is("PolarBear") {
                Some(0.34375)
            } else if info.is("Rabbit") {
                Some(0.39)
            } else if info.is("Sheep") {
                Some(0.65625)
            } else if info.is("Squid") {
                Some(0.37)
            } else if info.is("Strider") {
                Some(0.4375)
            } else if info.is("Villager") {
                Some(0.63)
            } else if info.is("Wolf") {
                Some(0.34375)
            } else if info.is("ZombieVillager") {
                Some(0.67)
            } else if info.is("ZombifiedPiglin") {
                Some(0.78)
            } else if info.is("Zombie") {
                Some(0.775)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(eye) = baby_eye {
            let eye = if info.is("Goat") && self.pose == pose::LONG_JUMPING {
                eye * 0.7
            } else {
                eye
            };
            return eye * self.scale;
        }
        let (_, height) = self.dimensions();
        base_eye * height / base_height
    }

    /// `EntityAnchorArgument.Anchor.apply` for this entity: feet or eyes.
    pub fn anchor_position(&self, anchor: i32) -> Vec3 {
        if anchor == 1 {
            Vec3::new(
                self.pos.x,
                self.pos.y + self.eye_height() as f64,
                self.pos.z,
            )
        } else {
            self.pos
        }
    }

    /// `EntityDimensions.makeBoundingBox`: min and max corners. Hanging
    /// entities are attached to a block and thin along its wall
    /// (`ItemFrame.createBoundingBox`, `Painting.calculateBoundingBox`).
    pub fn bounding_box(&self) -> ([f64; 3], [f64; 3]) {
        if self.info().is("ItemFrame") {
            let size = if self.has_framed_map() { 0.5 } else { 0.375 };
            let thin = 0.03125;
            let direction = self.hanging_direction.unwrap_or(3);
            let block = self.hanging_block();
            let offset = direction_vector(direction);
            let position = [
                block[0] + 0.5 - offset[0] * 0.46875,
                block[1] + 0.5 - offset[1] * 0.46875,
                block[2] + 0.5 - offset[2] * 0.46875,
            ];
            let (x, y, z) = match direction {
                // DOWN, UP: flat on a floor or ceiling.
                0 | 1 => (size, thin, size),
                // NORTH, SOUTH: thin along Z.
                2 | 3 => (size, size, thin),
                // WEST, EAST: thin along X.
                _ => (thin, size, size),
            };
            return (
                [position[0] - x, position[1] - y, position[2] - z],
                [position[0] + x, position[1] + y, position[2] + z],
            );
        }
        if self.info().is("Painting") {
            let (width, height) = self
                .painting_size
                .map(|(w, h)| (w.clamp(1, 16), h.clamp(1, 16)))
                .unwrap_or((1, 1));
            let (width, height) = (width as f64, height as f64);
            // Paintings are only placed on horizontal walls.
            let direction = match self.hanging_direction.unwrap_or(3) {
                2..=5 => self.hanging_direction.unwrap_or(3),
                _ => 3,
            };
            let block = self.hanging_block();
            let offset = direction_vector(direction);
            let attached = [
                block[0] + 0.5 - offset[0] * 0.46875,
                block[1] + 0.5 - offset[1] * 0.46875,
                block[2] + 0.5 - offset[2] * 0.46875,
            ];
            let left = direction_vector(counter_clockwise(direction));
            let horizontal = if width as i32 % 2 == 0 { 0.5 } else { 0.0 };
            let vertical = if height as i32 % 2 == 0 { 0.5 } else { 0.0 };
            let position = [
                attached[0] + left[0] * horizontal,
                attached[1] + vertical,
                attached[2] + left[2] * horizontal,
            ];
            let (x, z) = if matches!(direction, 4 | 5) {
                (0.0625, width)
            } else {
                (width, 0.0625)
            };
            return (
                [
                    position[0] - x / 2.0,
                    position[1] - height / 2.0,
                    position[2] - z / 2.0,
                ],
                [
                    position[0] + x / 2.0,
                    position[1] + height / 2.0,
                    position[2] + z / 2.0,
                ],
            );
        }
        if self.info().is("Shulker") {
            return self.shulker_box();
        }
        let (width, height) = self.dimensions();
        let w = (width / 2.0) as f64;
        let h = height as f64;
        (
            [self.pos.x - w, self.pos.y, self.pos.z - w],
            [self.pos.x + w, self.pos.y + h, self.pos.z + w],
        )
    }

    fn hanging_block(&self) -> [f64; 3] {
        let block = self.hanging_pos.unwrap_or_else(|| {
            [
                self.pos.x.floor() as i32,
                self.pos.y.floor() as i32,
                self.pos.z.floor() as i32,
            ]
        });
        [block[0] as f64, block[1] as f64, block[2] as f64]
    }

    /// `HangingEntity.recalculateBoundingBox`: keep `pos` at the box center.
    fn recenter_hanging(&mut self) {
        if self.hanging_pos.is_none() {
            return;
        }
        let (min, max) = self.bounding_box();
        self.pos = Vec3::new(
            (min[0] + max[0]) / 2.0,
            (min[1] + max[1]) / 2.0,
            (min[2] + max[2]) / 2.0,
        );
        self.base = self.pos;
    }

    /// `Shulker.makeBoundingBox`: a unit cube that grows toward the face
    /// opposite its attachment as the lid opens.
    fn shulker_box(&self) -> ([f64; 3], [f64; 3]) {
        let size = self.scale as f64;
        let progress = shulker_physical_peek(self.shulker_peek) as f64;
        let direction = match self.shulker_attach_face {
            // Opposite of DOWN, UP, NORTH, SOUTH, WEST, EAST.
            0 => (0.0, 1.0, 0.0),
            1 => (0.0, -1.0, 0.0),
            2 => (0.0, 0.0, 1.0),
            3 => (0.0, 0.0, -1.0),
            4 => (1.0, 0.0, 0.0),
            _ => (-1.0, 0.0, 0.0),
        };
        let half = size * 0.5;
        let mut min = [self.pos.x - half, self.pos.y, self.pos.z - half];
        let mut max = [self.pos.x + half, self.pos.y + size, self.pos.z + half];
        let movement = [
            direction.0 * progress * size,
            direction.1 * progress * size,
            direction.2 * progress * size,
        ];
        for (axis, movement) in movement.into_iter().enumerate() {
            if movement < 0.0 {
                min[axis] += movement;
            } else {
                max[axis] += movement;
            }
        }
        (min, max)
    }

    fn redirectable(&self, tags: &Tags) -> bool {
        tags.contains(
            "minecraft:entity_type",
            "minecraft:redirectable_projectile",
            self.type_id as u32,
        )
    }

    /// `Entity.isPickable`. Hanging entities and `interaction` entities have
    /// boxes modeled here; dragon parts still do not.
    pub fn is_pickable(&self, tags: &Tags) -> bool {
        let info = self.info();
        if info.is("ArmorStand") {
            return self.armor_stand_flags & 16 == 0;
        }
        if info.is("EnderDragon") {
            return false;
        }
        if info.is("HangingEntity") || info.is("Interaction") {
            return true;
        }
        if info.living {
            return true;
        }
        if info.is("ShulkerBullet") {
            return true;
        }
        if info.is("Projectile") {
            return self.redirectable(tags) && !(info.is("AbstractArrow") && self.in_ground);
        }
        [
            "AbstractBoat",
            "AbstractMinecart",
            "PrimedTnt",
            "FallingBlockEntity",
            "EndCrystal",
        ]
        .iter()
        .any(|c| info.is(c))
    }

    /// `Entity.getPickRadius`: pickable projectiles have a generous box.
    pub fn pick_radius(&self, tags: &Tags) -> f32 {
        if self.info().is("Projectile") && self.is_pickable(tags) {
            1.0
        } else {
            0.0
        }
    }

    /// `Entity.isAttackable`.
    pub fn is_attackable(&self, tags: &Tags) -> bool {
        let info = self.info();
        if info.is("AbstractArrow") {
            return self.redirectable(tags);
        }
        ![
            "ExperienceOrb",
            "ItemEntity",
            "FallingBlockEntity",
            "FireworkRocketEntity",
            "EyeOfEnder",
        ]
        .iter()
        .any(|c| info.is(c))
    }

    /// What this entity wears and holds, as last sent by the server.
    pub fn equipment(&self) -> &Equipment {
        &self.equipment
    }

    /// `Entity.canBePickedFromInside`: vanilla's default is true, so the
    /// crosshair can pick an entity whose box contains the eyes. Only a
    /// sulfur cube carrying something in its body slot says no.
    pub fn can_be_picked_from_inside(&self) -> bool {
        !self.info().is("SulfurCube") || self.equipment.body.is_none()
    }

    /// `Entity.hurtClient` for a player's attack: whether the client
    /// itself counts the hit as landed. True for other players and
    /// vehicles; for mobs only the server knows.
    pub fn hurt_client(&self) -> bool {
        let info = self.info();
        ["Player", "VehicleEntity", "ShulkerBullet", "EndCrystal"]
            .iter()
            .any(|c| info.is(c))
    }

    fn interval(&self) -> i32 {
        self.info().update_interval.min(i32::MAX as u32) as i32
    }

    fn snap_to(&mut self, pos: Vec3, y_rot: f32, x_rot: f32) {
        self.pos = pos;
        self.y_rot = y_rot;
        self.x_rot = x_rot;
        self.stepped.reset();
        self.linear.1 = 0;
    }

    fn interpolating(&self) -> bool {
        match self.info().interpolation {
            Interpolation::Snap => false,
            Interpolation::Linear(_) => self.linear.1 > 0,
            Interpolation::Stepped => !self.stepped.remaining_steps.is_empty(),
        }
    }

    /// `Entity.moveOrInterpolateTo`.
    fn move_or_interpolate_to(&mut self, path: Option<PositionPath>, rot: Option<(f32, f32)>) {
        let interpolation = self.info().interpolation;
        if interpolation == Interpolation::Snap {
            if let Some(path) = path {
                self.pos = path.end();
            }
            if let Some((y_rot, x_rot)) = rot {
                self.y_rot = y_rot;
                self.x_rot = x_rot;
            }
            return;
        }
        // AbstractInterpolationHandler.interpolateTo.
        let active = self.interpolating();
        let current = match (active, interpolation) {
            (true, Interpolation::Stepped) => self.stepped.target,
            (true, _) => self.linear.0,
            _ => PosRot {
                pos: self.pos,
                y_rot: self.y_rot,
                x_rot: self.x_rot,
            },
        };
        let path = path.unwrap_or(PositionPath::Linear(current.pos));
        let (y_rot, x_rot) = rot.unwrap_or((current.y_rot, current.x_rot));
        let end = path.end();
        let steps = match interpolation {
            Interpolation::Linear(steps) => steps as i32,
            _ => self.interval(),
        };
        if steps == 0 {
            self.snap_to(end, y_rot, x_rot);
            return;
        }
        let wanted = PosRot {
            pos: end,
            y_rot,
            x_rot,
        };
        if active && current == wanted {
            return;
        }
        match interpolation {
            Interpolation::Linear(steps) => self.linear = (wanted, steps),
            _ => {
                // SteppedInterpolationHandler.startInterpolating.
                if !active {
                    self.stepped.last_step = PosRot {
                        pos: self.pos,
                        y_rot: self.y_rot,
                        x_rot: self.x_rot,
                    };
                    self.stepped.current_step_ticks = 1.0;
                }
                if end == self.stepped.target.pos {
                    self.stepped.add_step(end, y_rot, x_rot, steps);
                } else {
                    self.stepped.add_steps(&path, y_rot, x_rot, steps);
                }
                self.stepped.target = wanted;
            }
        }
    }

    /// `Entity.commonTick`: `getInterpolation().interpolate()`.
    fn tick(&mut self, relative_tick_speed: f32) {
        match self.info().interpolation {
            Interpolation::Snap => {}
            Interpolation::Linear(_) => {
                // LinearInterpolationHandler.doInterpolate.
                let (target, remaining) = self.linear;
                if remaining == 0 {
                    return;
                }
                let alpha = 1.0 / remaining as f64;
                self.pos = lerp_vec(self.pos, target.pos, alpha);
                self.y_rot = (self.y_rot as f64
                    + alpha * math::wrap_degrees(target.y_rot - self.y_rot) as f64)
                    as f32;
                self.x_rot =
                    (self.x_rot as f64 + alpha * (target.x_rot as f64 - self.x_rot as f64)) as f32;
                self.linear.1 = remaining - 1;
            }
            Interpolation::Stepped => {
                if self.stepped.remaining_steps.is_empty() {
                    self.stepped.reset();
                    return;
                }
                let next = self.stepped.next();
                self.pos = next.pos;
                self.y_rot = next.y_rot;
                self.x_rot = next.x_rot;
                let interval = self.interval();
                self.stepped.advance(interval, relative_tick_speed);
            }
        }
        if self.info().is("Shulker") {
            self.update_shulker_peek();
        }
    }

    /// `Shulker.updatePeekAmount`.
    fn update_shulker_peek(&mut self) {
        let target = self.shulker_raw_peek as f32 * 0.01;
        if self.shulker_peek == target {
            return;
        }
        if self.shulker_peek > target {
            self.shulker_peek = (self.shulker_peek - 0.05).clamp(target, 1.0);
        } else {
            self.shulker_peek = (self.shulker_peek + 0.05).clamp(0.0, target);
        }
    }
}

/// A tab-list entry (`PlayerInfo`).
#[derive(Debug, Clone, Default)]
pub struct PlayerInfo {
    pub name: String,
    /// `GameType` ID: 3 is spectator.
    pub game_mode: i32,
    pub listed: bool,
    pub latency: i32,
    /// `PlayerInfo.chatSession`: the sender's `RemoteChatSession.Data`.
    pub chat_session: Option<crate::chat::ChatSession>,
}

/// Another player close to the bot.
#[derive(Debug, Clone)]
pub struct NearbyPlayer {
    pub name: String,
    pub uuid: Uuid,
    /// The entity ID, for [`Entities::get`].
    pub id: i32,
    pub pos: Vec3,
    pub distance: f64,
    /// Tab-list metadata supplied by the server, if available. Missing
    /// metadata only means no player-info entry is currently stored.
    pub info: Option<PlayerInfo>,
}

/// `EntityHitResult`: the entity under the crosshair and where the ray
/// meets its box.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EntityHit {
    pub id: i32,
    pub location: [f64; 3],
}

/// One value of a `ClientboundSetEntityDataPacket`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DataValue {
    Byte(u8),
    Int(i32),
    Float(f32),
    Bool(bool),
    Pose(i32),
    Direction(i32),
    OptionalInt(Option<i32>),
    Item(Option<ItemStack>),
    PaintingVariant {
        /// Registry ID; `None` for an inline variant.
        id: Option<i32>,
        /// Inline width and height in blocks.
        size: Option<(i32, i32)>,
    },
    Other,
}

/// The data items of a `set_entity_data` packet after the entity ID, by
/// index, up to the first whose type is not decoded (particles, other
/// variants, profiles). Inline painting variants stop after their
/// dimensions; their text components are not needed for picking.
pub(crate) fn decode_entity_data(mut body: &[u8]) -> Result<Vec<(u8, DataValue)>, DecodeError> {
    let buf = &mut body;
    let mut out = Vec::new();
    loop {
        let index = u8::decode(buf)?;
        if index == 0xff {
            return Ok(out);
        }
        // Serializer IDs, in EntityDataSerializers registration order.
        let value = match VarInt::decode(buf)?.0 {
            0 => DataValue::Byte(u8::decode(buf)?),
            1 => DataValue::Int(VarInt::decode(buf)?.0),
            2 => {
                rapidbot_buf::VarLong::decode(buf)?;
                DataValue::Other
            }
            3 => DataValue::Float(f32::decode(buf)?),
            4 => {
                String::decode(buf)?;
                DataValue::Other
            }
            5 => {
                rapidbot_nbt::Tag::decode(buf)?;
                DataValue::Other
            }
            6 => {
                if bool::decode(buf)? {
                    rapidbot_nbt::Tag::decode(buf)?;
                }
                DataValue::Other
            }
            7 => DataValue::Item(ItemStack::decode(buf)?),
            8 => DataValue::Bool(bool::decode(buf)?),
            // Rotations, Vector3f.
            9 | 39 => {
                for _ in 0..3 {
                    f32::decode(buf)?;
                }
                DataValue::Other
            }
            10 => {
                i64::decode(buf)?;
                DataValue::Other
            }
            11 => {
                if bool::decode(buf)? {
                    i64::decode(buf)?;
                }
                DataValue::Other
            }
            12 => DataValue::Direction(VarInt::decode(buf)?.0),
            // Block states, arm, dye.
            14 | 15 | 42 | 43 => {
                VarInt::decode(buf)?;
                DataValue::Other
            }
            // Optional unsigned int: used by firework rockets for the
            // entity they are attached to.
            19 => DataValue::OptionalInt(if bool::decode(buf)? {
                Some(VarInt::decode(buf)?.0)
            } else {
                None
            }),
            13 => {
                if bool::decode(buf)? {
                    Uuid::decode(buf)?;
                }
                DataValue::Other
            }
            // VillagerData: type, profession, level.
            18 => {
                for _ in 0..3 {
                    VarInt::decode(buf)?;
                }
                DataValue::Other
            }
            20 => DataValue::Pose(VarInt::decode(buf)?.0),
            // Holder<PaintingVariant>: VarInt 0 followed by the inline variant,
            // otherwise registry ID + 1.
            34 => {
                let holder = VarInt::decode(buf)?.0;
                if holder == 0 {
                    let width = VarInt::decode(buf)?.0;
                    let height = VarInt::decode(buf)?.0;
                    String::decode(buf)?;
                    // The optional title and author components follow. No
                    // vanilla painting uses an inline holder, and the fields
                    // after this data item are not needed for picking.
                    out.push((
                        index,
                        DataValue::PaintingVariant {
                            id: None,
                            size: Some((width, height)),
                        },
                    ));
                    return Ok(out);
                }
                DataValue::PaintingVariant {
                    id: Some(holder - 1),
                    size: None,
                }
            }
            // Sniffer.State, armadillo/copper/weathering enums.
            35..=38 => DataValue::Int(VarInt::decode(buf)?.0),
            40 => {
                for _ in 0..4 {
                    f32::decode(buf)?;
                }
                DataValue::Other
            }
            _ => return Ok(out),
        };
        out.push((index, value));
    }
}

/// One `ProjectileUtil.getEntityHitResult` query.
pub struct EntityPick<'a> {
    /// The camera or projectile entity to exclude (`source`).
    pub except: i32,
    pub from: [f64; 3],
    pub to: [f64; 3],
    /// The box entities must touch (`Level.getEntities`).
    pub search: ([f64; 3], [f64; 3]),
    pub max_distance_sq: f64,
    pub tags: &'a Tags,
    /// The projectile's root vehicle: an entity sharing it never becomes
    /// the nearest hit, it only replaces a hit already at distance zero.
    pub root_vehicle: Option<i32>,
}

#[derive(Default)]
pub struct Entities {
    by_id: HashMap<i32, Entity>,
    /// Handed out in the order entities are added, for [`Entities::pick`]'s
    /// tie-break.
    next_spawn_order: u64,
    players: HashMap<Uuid, PlayerInfo>,
    /// `minecraft:painting_variant` dimensions by registry ID.
    painting_variants: Vec<(i32, i32)>,
    /// `ClientLevel.dragonParts`: the hit boxes of every tracked dragon.
    dragon_parts: Vec<DragonPart>,
}

/// `VecDeltaCodec.encode`: `Math.round(v * 4096)`.
fn steps(v: f64) -> i64 {
    (v * 4096.0 + 0.5).floor() as i64
}

fn apply_delta(base: f64, delta: i16) -> f64 {
    if delta == 0 {
        base
    } else {
        (steps(base) + delta as i64) as f64 / 4096.0
    }
}

/// `Shulker.getPhysicalPeek`.
fn shulker_physical_peek(amount: f32) -> f32 {
    0.5 - math::sin(((0.5 + amount) * std::f32::consts::PI) as f64) * 0.5
}

/// `AABB.clip`: where the segment first enters the box.
fn clip_box(min: [f64; 3], max: [f64; 3], from: [f64; 3], to: [f64; 3]) -> Option<[f64; 3]> {
    let d = [to[0] - from[0], to[1] - from[1], to[2] - from[2]];
    let mut scale = 1.0;
    rapidbot_world::raycast::box_entry(min, max, from, &mut scale, None, d)?;
    Some([
        from[0] + scale * d[0],
        from[1] + scale * d[1],
        from[2] + scale * d[2],
    ])
}

impl Entities {
    /// Clears the old level's entities, keeping the player list and registry data.
    pub(crate) fn clear_level(&mut self) {
        self.by_id.clear();
        self.dragon_parts.clear();
        self.next_spawn_order = 0;
    }

    pub fn get(&self, id: i32) -> Option<&Entity> {
        self.by_id.get(&id)
    }

    /// Insert a bare entity without an `AddEntity` packet, for tests.
    #[cfg(test)]
    pub(crate) fn insert_for_test(&mut self, mut entity: Entity) {
        entity.spawn_order = self.next_spawn_order;
        self.next_spawn_order += 1;
        self.by_id.insert(entity.id, entity);
    }

    /// Dimensions of the server's `minecraft:painting_variant` registry, in
    /// registry-ID order.
    pub(crate) fn set_painting_variants(&mut self, variants: Vec<(i32, i32)>) {
        self.painting_variants = variants;
    }

    /// `Entity.absSnapTo` for the locally controlled vehicle from
    /// `ClientboundMoveVehiclePacket`.
    pub fn snap_vehicle(&mut self, id: i32, pos: Vec3, y_rot: f32, x_rot: f32, on_ground: bool) {
        if let Some(entity) = self.by_id.get_mut(&id) {
            entity.base = pos;
            entity.on_ground = on_ground;
            entity.snap_to(pos, y_rot, x_rot);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Entity> {
        self.by_id.values()
    }

    /// `Level.getEntityCollisions` for the local player: entity boxes that
    /// stop movement (`canBeCollidedWith`). `player_bottom` is used by the
    /// happy ghast's client-side above-the-box rule.
    pub fn collision_boxes(&self, player_bottom: f64) -> Vec<Aabb> {
        self.by_id
            .values()
            .filter_map(|entity| {
                let info = entity.info();
                let alive = entity.health.is_none_or(|h| h > 0.0);
                // `HappyGhast.canBeCollidedWith`: an adult ghast is solid
                // when the player stands on top of it, or once it has
                // landed (`isOnStillTimeout`, which the client reads from
                // the synced `staysStill` flag).
                let collides = info.is("AbstractBoat")
                    || (info.is("Shulker") && alive)
                    || (info.is("HappyGhast")
                        && !entity.baby
                        && alive
                        && (player_bottom >= entity.bounding_box().1[1] || entity.stays_still));
                if !collides {
                    return None;
                }
                let (min, max) = entity.bounding_box();
                Some(Aabb::new(min[0], min[1], min[2], max[0], max[1], max[2]))
            })
            .collect()
    }

    /// `Level.getEntities(player, box)` filtered to the living ones, for the
    /// riptide spin's touch check: a spin that sweeps through a living
    /// entity's box ends early and bounces off it. The boxes are handed to
    /// the physics tick whole, which narrows them to the swept union. The
    /// local player is not among the tracked entities, so it is excluded the
    /// way `getEntities` excludes its source.
    pub fn living_boxes(&self) -> Vec<Aabb> {
        self.by_id
            .values()
            .filter(|entity| entity.is_living() && entity.health.is_none_or(|h| h > 0.0))
            .map(|entity| {
                let (min, max) = entity.bounding_box();
                Aabb::new(min[0], min[1], min[2], max[0], max[1], max[2])
            })
            .collect()
    }

    /// All currently tracked player entities, independent of tab-list
    /// membership or distance from the local player.
    pub fn players(&self) -> impl Iterator<Item = &Entity> {
        self.by_id.values().filter(|entity| entity.is_player())
    }

    pub fn player_info(&self, uuid: &Uuid) -> Option<&PlayerInfo> {
        self.players.get(uuid)
    }

    /// Everyone in the tab list.
    pub fn tab_list(&self) -> impl Iterator<Item = (&Uuid, &PlayerInfo)> {
        self.players.iter()
    }

    /// The name of a player entity, when the server has supplied player
    /// information for it.
    pub fn name_of(&self, entity: &Entity) -> Option<&str> {
        self.players.get(&entity.uuid).map(|p| p.name.as_str())
    }

    /// Other currently tracked player entities within `radius` blocks of
    /// `from`, nearest first. Available player-list metadata is copied into
    /// each result without interpreting its meaning.
    pub fn players_near(&self, from: Vec3, radius: f64, own_id: i32) -> Vec<NearbyPlayer> {
        let mut out: Vec<NearbyPlayer> = self
            .by_id
            .values()
            .filter(|e| e.is_player() && e.id != own_id)
            .filter_map(|e| {
                let (dx, dy, dz) = (e.pos.x - from.x, e.pos.y - from.y, e.pos.z - from.z);
                let distance = (dx * dx + dy * dy + dz * dz).sqrt();
                (distance <= radius).then(|| NearbyPlayer {
                    name: self
                        .players
                        .get(&e.uuid)
                        .map(|p| p.name.clone())
                        .unwrap_or_default(),
                    uuid: e.uuid,
                    id: e.id,
                    pos: e.pos,
                    distance,
                    info: self.players.get(&e.uuid).cloned(),
                })
            })
            .collect();
        out.sort_by(|a, b| a.distance.total_cmp(&b.distance));
        out
    }

    /// `EntitySelector.CAN_BE_PICKED`: not a spectator, and pickable.
    pub fn can_be_picked(&self, entity: &Entity, tags: &Tags) -> bool {
        let spectator = entity.is_player()
            && self
                .players
                .get(&entity.uuid)
                .is_some_and(|p| p.game_mode == 3);
        !spectator && entity.is_pickable(tags)
    }

    /// `ProjectileUtil.getEntityHitResult` for the crosshair: the nearest
    /// pickable entity the segment passes through, nearer than the query's
    /// distance limit.
    pub fn pick(&self, query: EntityPick<'_>) -> Option<EntityHit> {
        let mut nearest = query.max_distance_sq;
        let mut hovered: Option<EntityHit> = None;
        // Vanilla walks its entity sections in x, then z, then y order
        // (`EntitySectionStorage.forEachAccessibleNonEmptySection` packs the
        // section key as x, z, y), and each section's entities in the order
        // they were added. The order only matters between entities the ray
        // hits at exactly the same distance, but then it decides which one a
        // click reports.
        let mut candidates: Vec<&Entity> = self
            .by_id
            .values()
            .filter(|e| e.id != query.except)
            .collect();
        candidates.sort_by_key(|e| {
            let (x, y, z) = (
                crate::math::floor(e.pos.x),
                crate::math::floor(e.pos.y),
                crate::math::floor(e.pos.z),
            );
            (x >> 4, z >> 4, y >> 4, e.spawn_order)
        });
        for entity in candidates {
            let (min, max) = entity.bounding_box();
            let from = query.from;
            let touches = (0..3).all(|i| min[i] < query.search.1[i] && max[i] > query.search.0[i]);
            if !touches || !self.can_be_picked(entity, query.tags) {
                continue;
            }
            let radius = entity.pick_radius(query.tags) as f64;
            let min = [min[0] - radius, min[1] - radius, min[2] - radius];
            let max = [max[0] + radius, max[1] + radius, max[2] + radius];
            let clip = clip_box(min, max, from, query.to);
            let contains = (0..3).all(|i| from[i] >= min[i] && from[i] < max[i]);
            if contains {
                // `ProjectileUtil.getEntityHitResult`: an entity the eyes are
                // inside is only picked when it allows it.
                if nearest >= 0.0 && entity.can_be_picked_from_inside() {
                    hovered = Some(EntityHit {
                        id: entity.id,
                        location: clip.unwrap_or(from),
                    });
                    nearest = 0.0;
                }
            } else if let Some(location) = clip {
                let distance: f64 = (0..3)
                    .map(|i| (location[i] - from[i]) * (location[i] - from[i]))
                    .sum();
                if distance < nearest || nearest == 0.0 {
                    if Some(entity.id) == query.root_vehicle {
                        // Same root vehicle as the projectile: only
                        // replaces a hovered entity already at distance
                        // zero, and never lowers `nearest`.
                        if nearest == 0.0 {
                            hovered = Some(EntityHit {
                                id: entity.id,
                                location,
                            });
                        }
                    } else {
                        hovered = Some(EntityHit {
                            id: entity.id,
                            location,
                        });
                        nearest = distance;
                    }
                }
            }
        }
        // `Level.getEntities` appends the dragon parts after the tracked
        // entities, so theirs is the last say among equal distances.
        for part in &self.dragon_parts {
            if part.id == query.except || part.parent == query.except {
                continue;
            }
            let (min, max) = part.bounding_box();
            let from = query.from;
            let touches = (0..3).all(|i| min[i] < query.search.1[i] && max[i] > query.search.0[i]);
            if !touches {
                continue;
            }
            let clip = clip_box(min, max, from, query.to);
            let contains = (0..3).all(|i| from[i] >= min[i] && from[i] < max[i]);
            if contains {
                if nearest >= 0.0 {
                    hovered = Some(EntityHit {
                        id: part.id,
                        location: clip.unwrap_or(from),
                    });
                    nearest = 0.0;
                }
            } else if let Some(location) = clip {
                let distance: f64 = (0..3)
                    .map(|i| (location[i] - from[i]) * (location[i] - from[i]))
                    .sum();
                if distance < nearest || nearest == 0.0 {
                    hovered = Some(EntityHit {
                        id: part.id,
                        location,
                    });
                    nearest = distance;
                }
            }
        }
        hovered
    }

    /// `ClientLevel.tickEntities` for everything but the local player.
    /// Returns the target IDs of attached firework rockets: the caller is
    /// the local player's vehicle and applies their `FireworkRocketEntity`
    /// boost after its own tick.
    ///
    /// `runs_normally` is `TickRateManager.runsNormally`: on a frozen tick,
    /// `isEntityFrozen` skips every entity except players and the entities
    /// they ride. `relative_tick_speed` is `getRelativeTickSpeed`, which
    /// speeds up stepped interpolation on a fast server.
    pub fn tick(
        &mut self,
        runs_normally: bool,
        relative_tick_speed: f32,
        player_vehicle: Option<i32>,
    ) -> Vec<i32> {
        let mut attached = Vec::new();
        let mut dragon_updates = Vec::new();
        for entity in self.by_id.values_mut() {
            if !runs_normally && !entity.is_player() && Some(entity.id) != player_vehicle {
                continue;
            }
            entity.tick(relative_tick_speed);
            if let Some(flight) = &mut entity.flight {
                // `EnderDragon.aiStep`: record the flight history and then
                // place the parts around the new position.
                flight.record(entity.pos.y, entity.y_rot);
                dragon_updates.push((
                    entity.id,
                    dragon_part_positions(entity.pos, entity.y_rot, flight),
                ));
            }
            if let Some(target) = entity.firework_attached_to {
                attached.push(target);
            }
        }
        for (parent, positions) in dragon_updates {
            for part in self.dragon_parts.iter_mut().filter(|p| p.parent == parent) {
                let index = (part.id - parent - 1) as usize;
                if let Some(position) = positions.get(index) {
                    part.pos = *position;
                }
            }
        }
        // `onTrackingEnd`: parts go with their dragon.
        let alive: std::collections::HashSet<i32> = self.by_id.keys().copied().collect();
        self.dragon_parts
            .retain(|part| alive.contains(&part.parent));
        attached
    }

    /// `ClientboundAddEntityPacket`. Returns the entity if it was added.
    pub fn add_entity(&mut self, mut body: &[u8]) -> Result<Option<&Entity>, DecodeError> {
        let buf = &mut body;
        let id = VarInt::decode(buf)?.0;
        let uuid = Uuid::decode(buf)?;
        let type_id = VarInt::decode(buf)?.0 as usize;
        let pos = Vec3::new(f64::decode(buf)?, f64::decode(buf)?, f64::decode(buf)?);
        let _movement = LpVec3::decode(buf)?;
        let x_rot = unpack_degrees(i8::decode(buf)?);
        let y_rot = unpack_degrees(i8::decode(buf)?);
        let _y_head_rot = unpack_degrees(i8::decode(buf)?);
        let data = VarInt::decode(buf)?.0;
        let Some(kind) = Registry::get().entity_types.get(type_id) else {
            return Ok(None);
        };
        let mut entity = Entity {
            id,
            uuid,
            kind: kind.as_str(),
            spawn_order: 0,
            type_id,
            pos,
            y_rot,
            x_rot,
            on_ground: false,
            base: pos,
            stepped: Stepped::default(),
            linear: (PosRot::default(), 0),
            flags: 0,
            pose: pose::STANDING,
            health: None,
            scale: 1.0,
            baby: false,
            cube_mob_size: 1,
            puff_state: 0,
            salmon_size: 1,
            phantom_size: 0,
            sniffer_state: 0,
            shulker_attach_face: 0,
            shulker_raw_peek: 0,
            shulker_peek: 0.0,
            armor_stand_flags: 0,
            in_ground: false,
            interaction_width: 1.0,
            interaction_height: 1.0,
            hanging_direction: None,
            hanging_pos: None,
            painting_size: None,
            framed_item: None,
            firework_attached_to: None,
            stays_still: false,
            flight: None,
            equipment: Equipment::default(),
        };
        if entity.info().is("HangingEntity") {
            // The add packet carries the attached block, not the box center.
            // `setDirection` puts the entity at the center of that box.
            entity.hanging_direction = Some(data);
            entity.hanging_pos = Some([
                pos.x.floor() as i32,
                pos.y.floor() as i32,
                pos.z.floor() as i32,
            ]);
            entity.recenter_hanging();
        }
        let dragon = entity.info().is("EnderDragon");
        if dragon {
            entity.flight = Some(Box::default());
        }
        entity.spawn_order = self.next_spawn_order;
        self.next_spawn_order += 1;
        self.by_id.insert(id, entity);
        if dragon {
            // `EnderDragon`'s constructor creates the parts; they are placed
            // by the first `aiStep`, so they start at the origin.
            for (offset, name, width, height) in DRAGON_PART_LAYOUT {
                self.dragon_parts.push(DragonPart {
                    id: id + offset,
                    parent: id,
                    name,
                    size: (width, height),
                    pos: Vec3::ZERO,
                });
            }
        }
        Ok(self.by_id.get(&id))
    }

    /// `ClientboundRemoveEntitiesPacket`.
    pub fn remove_entities(&mut self, mut body: &[u8]) -> Result<(), DecodeError> {
        let mut removed = Vec::new();
        for id in Vec::<VarInt>::decode(&mut body)? {
            self.by_id.remove(&id.0);
            removed.push(id.0);
        }
        self.dragon_parts
            .retain(|part| !removed.contains(&part.parent) && !removed.contains(&part.id));
        Ok(())
    }

    /// `ClientboundMoveEntityPacket.Pos` / `PosRot`: entity ID, properties
    /// (on-ground bit and step count), the deltas (`VecDelta.read`), and
    /// for `PosRot` two rotation bytes.
    pub fn move_entity(&mut self, mut body: &[u8], has_rotation: bool) -> Result<(), DecodeError> {
        let buf = &mut body;
        let id = VarInt::decode(buf)?.0;
        let properties = VarInt::decode(buf)?.0;
        let step_count = (properties as u32 >> 1) as usize;
        let Some(entity) = self.by_id.get_mut(&id) else {
            return Ok(());
        };
        entity.on_ground = properties & 1 != 0;
        let delta = |buf: &mut &[u8], base: Vec3| -> Result<Vec3, DecodeError> {
            let (xa, ya, za) = (i16::decode(buf)?, i16::decode(buf)?, i16::decode(buf)?);
            Ok(Vec3::new(
                apply_delta(base.x, xa),
                apply_delta(base.y, ya),
                apply_delta(base.z, za),
            ))
        };
        // VecDelta.decode.
        let path = if step_count == 0 {
            PositionPath::Linear(delta(buf, entity.base)?)
        } else {
            let mut base = entity.base;
            let mut steps = Vec::with_capacity(step_count.min(64));
            for _ in 0..step_count {
                let ticks = VarInt::decode(buf)?.0;
                base = delta(buf, base)?;
                steps.push((base, ticks));
            }
            PositionPath::Stepped(steps)
        };
        let rot = if has_rotation {
            Some((
                unpack_degrees(i8::decode(buf)?),
                unpack_degrees(i8::decode(buf)?),
            ))
        } else {
            None
        };
        entity.base = path.end();
        entity.move_or_interpolate_to(Some(path), rot);
        Ok(())
    }

    /// `ClientboundMoveEntityPacket.Rot`.
    pub fn rotate_entity(&mut self, mut body: &[u8]) -> Result<(), DecodeError> {
        let buf = &mut body;
        let id = VarInt::decode(buf)?.0;
        let on_ground = bool::decode(buf)?;
        let rot = (
            unpack_degrees(i8::decode(buf)?),
            unpack_degrees(i8::decode(buf)?),
        );
        if let Some(entity) = self.by_id.get_mut(&id) {
            entity.on_ground = on_ground;
            entity.move_or_interpolate_to(None, Some(rot));
        }
        Ok(())
    }

    /// `ClientboundEntityPositionSyncPacket` (`handleEntityPositionSync`).
    pub fn position_sync(&mut self, mut body: &[u8]) -> Result<(), DecodeError> {
        let buf = &mut body;
        let id = VarInt::decode(buf)?.0;
        let path = PositionPath::decode(buf)?;
        let (y_rot, x_rot) = (f32::decode(buf)?, f32::decode(buf)?);
        let on_ground = bool::decode(buf)?;
        let Some(entity) = self.by_id.get_mut(&id) else {
            return Ok(());
        };
        let pos = path.end();
        entity.on_ground = on_ground;
        entity.base = pos;
        let (dx, dy, dz) = (
            entity.pos.x - pos.x,
            entity.pos.y - pos.y,
            entity.pos.z - pos.z,
        );
        if dx * dx + dy * dy + dz * dz > 4096.0 {
            entity.snap_to(pos, y_rot, x_rot);
        } else {
            entity.move_or_interpolate_to(Some(path), Some((y_rot, x_rot)));
        }
        Ok(())
    }

    /// `ClientboundTeleportEntityPacket` (`handleTeleportEntity`).
    pub fn teleport_entity(&mut self, mut body: &[u8]) -> Result<(), DecodeError> {
        let buf = &mut body;
        let id = VarInt::decode(buf)?.0;
        let change = PositionMoveRotation::decode(buf)?;
        let relatives = i32::decode(buf)?;
        let on_ground = bool::decode(buf)?;
        let Some(entity) = self.by_id.get_mut(&id) else {
            return Ok(());
        };
        entity.on_ground = on_ground;
        // PositionMoveRotation.calculateAbsolute against where it is now.
        let rel =
            |bit: i32, current: f64, v: f64| if relatives & bit != 0 { current + v } else { v };
        let pos = Vec3::new(
            rel(1, entity.pos.x, change.position.x),
            rel(2, entity.pos.y, change.position.y),
            rel(4, entity.pos.z, change.position.z),
        );
        let y_rot = if relatives & 8 != 0 {
            entity.y_rot + change.y_rot
        } else {
            change.y_rot
        };
        let x_rot = if relatives & 16 != 0 {
            entity.x_rot + change.x_rot
        } else {
            change.x_rot
        };
        let x_rot = x_rot.clamp(-90.0, 90.0);
        let (dx, dy, dz) = (
            entity.pos.x - pos.x,
            entity.pos.y - pos.y,
            entity.pos.z - pos.z,
        );
        if dx * dx + dy * dy + dz * dz > 4096.0 {
            entity.snap_to(pos, y_rot, x_rot);
        } else {
            entity.move_or_interpolate_to(Some(PositionPath::Linear(pos)), Some((y_rot, x_rot)));
        }
        Ok(())
    }

    /// `ClientboundSetEquipmentPacket`: the entity ID, then pairs of a slot
    /// byte (its high bit means another pair follows) and a stack. Slots are
    /// validated while decoding, as vanilla's constructor does, so a bad slot
    /// fails even for an entity the client does not have.
    pub fn set_equipment(&mut self, mut body: &[u8]) -> Result<(), DecodeError> {
        let id = VarInt::decode(&mut body)?.0;
        let mut slots = Vec::new();
        loop {
            let raw = u8::decode(&mut body)?;
            let stack = ItemStack::decode(&mut body)?;
            // `EquipmentSlot.VALUES.get(slotId & 127)`: an unknown slot is a
            // packet error, as it is vanilla.
            let slot =
                rapidbot_world::item::EquipmentSlot::from_equipment_packet((raw & 0x7f) as usize)
                    .ok_or_else(|| {
                    DecodeError::Custom(format!("unknown equipment slot {}", raw & 0x7f))
                })?;
            slots.push((slot, stack));
            if raw & 0x80 == 0 {
                break;
            }
        }
        let Some(entity) = self.by_id.get_mut(&id) else {
            return Ok(());
        };
        for (slot, stack) in slots {
            *entity.equipment.slot_mut(slot) = stack;
        }
        Ok(())
    }

    /// `ClientboundSetEntityDataPacket` for another entity: `body` starts
    /// after the entity ID.
    pub(crate) fn set_entity_data(&mut self, id: i32, body: &[u8]) -> Result<(), DecodeError> {
        let painting_variants = self.painting_variants.clone();
        let Some(entity) = self.by_id.get_mut(&id) else {
            return Ok(());
        };
        let info = entity.info();
        for (index, value) in decode_entity_data(body)? {
            match (index, value) {
                (0, DataValue::Byte(flags)) => entity.flags = flags,
                (6, DataValue::Pose(pose)) => entity.pose = pose,
                (9, DataValue::OptionalInt(target)) if info.is("FireworkRocketEntity") => {
                    entity.firework_attached_to = target;
                }
                (9, DataValue::Float(health)) if info.living => entity.health = Some(health),
                (15, DataValue::Byte(flags)) if info.is("ArmorStand") => {
                    entity.armor_stand_flags = flags
                }
                (10, DataValue::Bool(in_ground)) if info.is("AbstractArrow") => {
                    entity.in_ground = in_ground
                }
                (8, DataValue::Direction(direction)) if info.is("HangingEntity") => {
                    entity.hanging_direction = Some(direction);
                    entity.recenter_hanging();
                }
                (8, DataValue::Float(width)) if info.is("Interaction") => {
                    entity.interaction_width = width;
                }
                (9, DataValue::Float(height)) if info.is("Interaction") => {
                    entity.interaction_height = height;
                }
                (9, DataValue::PaintingVariant { id, size }) if info.is("Painting") => {
                    entity.painting_size = size.or_else(|| {
                        id.and_then(|id| {
                            usize::try_from(id)
                                .ok()
                                .and_then(|id| painting_variants.get(id).copied())
                        })
                    });
                    entity.recenter_hanging();
                }
                (9, DataValue::Item(item)) if info.is("ItemFrame") => {
                    entity.framed_item = item;
                }
                (16, DataValue::Direction(face)) if info.is("Shulker") => {
                    entity.shulker_attach_face = face;
                }
                (17, DataValue::Byte(peek)) if info.is("Shulker") => {
                    entity.shulker_raw_peek = peek as i8;
                }
                (16, DataValue::Bool(baby))
                    if info.is("AgeableMob") || info.is("Zombie") || info.is("Zoglin") =>
                {
                    entity.baby = baby;
                }
                (17, DataValue::Bool(baby)) if info.is("Piglin") => {
                    entity.baby = baby;
                }
                (18, DataValue::Int(size)) if info.is("AbstractCubeMob") => {
                    entity.cube_mob_size = size;
                }
                (17, DataValue::Int(state)) if info.is("Pufferfish") => {
                    entity.puff_state = state;
                }
                (17, DataValue::Int(size)) if info.is("Salmon") => {
                    entity.salmon_size = size;
                }
                (16, DataValue::Int(size)) if info.is("Phantom") => {
                    entity.phantom_size = size;
                }
                (18, DataValue::Int(state)) if info.is("Sniffer") => {
                    entity.sniffer_state = state;
                }
                (19, DataValue::Bool(stays_still)) if info.is("HappyGhast") => {
                    entity.stays_still = stays_still;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The `scale` attribute of another entity, from `update_attributes`.
    pub(crate) fn set_scale(&mut self, id: i32, scale: f64) {
        if let Some(entity) = self.by_id.get_mut(&id) {
            entity.scale = scale as f32;
        }
    }

    /// `ClientboundPlayerInfoUpdatePacket`: an action bit set, then per
    /// player a UUID and the data of each action in order. Returns the
    /// names of newly added players.
    ///
    /// `profile_keys` are Mojang's `PROFILE_KEY` service keys, when the
    /// caller has them: a chat session whose key Mojang did not sign is
    /// dropped, as `PlayerInfo.initializeChatSession` does. Without a key set
    /// there is nothing to check against, so the announced key is trusted.
    pub fn player_info_update(
        &mut self,
        mut body: &[u8],
        profile_keys: Option<&rapidbot_auth::ServicesKeySet>,
    ) -> Result<Vec<String>, DecodeError> {
        let buf = &mut body;
        let actions = u8::decode(buf)?;
        let count = VarInt::decode(buf)?.0;
        let mut added = Vec::new();
        for _ in 0..count {
            let uuid = Uuid::decode(buf)?;
            if actions & 1 != 0 {
                let name = BoundedString::<16>::decode(buf)?.0;
                let _properties = Vec::<ProfileProperty>::decode(buf)?;
                added.push(name.clone());
                self.players.entry(uuid).or_default().name = name;
            }
            let info = self.players.entry(uuid).or_default();
            if actions & 2 != 0 {
                // RemoteChatSession.Data: session ID, expiry, key, signature.
                info.chat_session = if bool::decode(buf)? {
                    let session_id = Uuid::decode(buf)?;
                    let expires_at = i64::decode(buf)?;
                    let public_key_der = ByteArray::decode(buf)?.0;
                    let key_signature = ByteArray::decode(buf)?.0;
                    let signed = profile_keys.is_none_or(|keys| {
                        keys.validate_profile_key(uuid, expires_at, &public_key_der, &key_signature)
                    });
                    if signed {
                        Some(crate::chat::ChatSession {
                            session_id,
                            expires_at,
                            public_key_der,
                        })
                    } else {
                        tracing::warn!(
                            %uuid,
                            "ignoring a chat session whose profile key Mojang did not sign"
                        );
                        None
                    }
                } else {
                    None
                };
            }
            if actions & 4 != 0 {
                info.game_mode = VarInt::decode(buf)?.0;
            }
            if actions & 8 != 0 {
                info.listed = bool::decode(buf)?;
            }
            if actions & 16 != 0 {
                info.latency = VarInt::decode(buf)?.0;
            }
            if actions & 32 != 0 && bool::decode(buf)? {
                rapidbot_nbt::Tag::decode(buf)?;
            }
            if actions & 64 != 0 {
                VarInt::decode(buf)?;
            }
            if actions & 128 != 0 {
                bool::decode(buf)?;
            }
        }
        Ok(added)
    }

    /// `ClientboundPlayerInfoRemovePacket`.
    pub fn player_info_remove(&mut self, mut body: &[u8]) -> Result<(), DecodeError> {
        for uuid in Vec::<Uuid>::decode(&mut body)? {
            self.players.remove(&uuid);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rapidbot_buf::Encode;
    use rapidbot_world::item::ItemData;

    fn type_id(name: &str) -> i32 {
        Registry::get()
            .entity_types
            .iter()
            .position(|n| n == name)
            .unwrap() as i32
    }

    fn add(e: &mut Entities, id: i32, kind: &str, pos: [f64; 3]) {
        add_with_data(e, id, kind, pos, 0);
    }

    fn add_with_data(e: &mut Entities, id: i32, kind: &str, pos: [f64; 3], data: i32) {
        let mut add = Vec::new();
        VarInt(id).encode(&mut add);
        Uuid::from_u128(id as u128).encode(&mut add);
        VarInt(type_id(kind)).encode(&mut add);
        for v in pos {
            v.encode(&mut add);
        }
        // No movement, three rotation bytes, data.
        add.extend_from_slice(&[0, 0, 0, 0]);
        VarInt(data).encode(&mut add);
        e.add_entity(&add).unwrap().unwrap();
    }

    fn mv(e: &mut Entities, id: i32, delta: [i16; 3]) {
        let mut body = Vec::new();
        VarInt(id).encode(&mut body);
        VarInt(1).encode(&mut body);
        for v in delta {
            v.encode(&mut body);
        }
        e.move_entity(&body, false).unwrap();
    }

    fn set_bool(e: &mut Entities, id: i32, index: u8, value: bool) {
        let data = [index, 8, u8::from(value), 0xff];
        e.set_entity_data(id, &data).unwrap();
    }

    fn set_byte(e: &mut Entities, id: i32, index: u8, value: u8) {
        let data = [index, 0, value, 0xff];
        e.set_entity_data(id, &data).unwrap();
    }

    fn set_int(e: &mut Entities, id: i32, index: u8, value: i32) {
        set_varint(e, id, index, 1, value);
    }

    fn set_varint(e: &mut Entities, id: i32, index: u8, serializer: i32, value: i32) {
        let mut data = vec![index];
        VarInt(serializer).encode(&mut data);
        VarInt(value).encode(&mut data);
        data.push(0xff);
        e.set_entity_data(id, &data).unwrap();
    }

    fn set_pose(e: &mut Entities, id: i32, pose: i32) {
        set_varint(e, id, 6, 20, pose);
    }

    fn assert_dims(e: &Entities, id: i32, expected: (f32, f32)) {
        let actual = e.get(id).unwrap().dimensions();
        assert!(
            (actual.0 - expected.0).abs() < 1e-5 && (actual.1 - expected.1).abs() < 1e-5,
            "entity {id}: got {actual:?}, expected {expected:?}"
        );
    }

    #[test]
    fn relative_moves_use_4096ths() {
        assert_eq!(apply_delta(10.0, 4096), 11.0);
        assert_eq!(apply_delta(10.0, -2048), 9.5);
        assert_eq!(apply_delta(10.3, 0), 10.3);
    }

    #[test]
    fn movement_packets_update_on_ground() {
        let mut e = Entities::default();
        add(&mut e, 1, "minecraft:oak_boat", [0.0, 64.0, 0.0]);
        assert!(!e.get(1).unwrap().on_ground);
        mv(&mut e, 1, [0, 0, 0]);
        assert!(e.get(1).unwrap().on_ground);
    }

    #[test]
    fn tracks_players_nearby() {
        let mut e = Entities::default();
        let uuid = Uuid::from_u128(42);

        let session = Uuid::from_u128(99);
        let mut info = vec![1u8 | 2 | 4 | 8 | 16, 1];
        uuid.encode(&mut info);
        "PlayerOne".encode(&mut info);
        info.push(0); // no properties
        info.push(1); // has a chat session
        session.encode(&mut info);
        1_700_000_000_000i64.encode(&mut info);
        ByteArray(vec![1, 2, 3]).encode(&mut info); // public key
        ByteArray(vec![4, 5]).encode(&mut info); // Mojang's signature
        info.push(3); // spectator
        info.push(1); // listed
        VarInt(73).encode(&mut info);
        assert_eq!(e.player_info_update(&info, None).unwrap(), ["PlayerOne"]);

        add(&mut e, 42, "minecraft:player", [5.0, 64.0, 0.0]);
        assert!(e.get(42).unwrap().is_player());

        let near = e.players_near(Vec3::new(0.0, 64.0, 0.0), 10.0, 1);
        assert_eq!(near.len(), 1);
        assert_eq!((near[0].name.as_str(), near[0].id), ("PlayerOne", 42));
        assert_eq!(near[0].distance, 5.0);
        let player_info = near[0].info.as_ref().unwrap();
        assert_eq!(player_info.name, "PlayerOne");
        assert_eq!(player_info.game_mode, 3);
        assert!(player_info.listed);
        assert_eq!(player_info.latency, 73);
        let session = player_info.chat_session.as_ref().unwrap();
        assert_eq!(session.session_id, Uuid::from_u128(99));
        assert_eq!(session.expires_at, 1_700_000_000_000);
        assert_eq!(session.public_key_der, [1, 2, 3]);
        assert!(e.players_near(Vec3::new(0.0, 64.0, 0.0), 3.0, 1).is_empty());
        assert!(
            e.players_near(Vec3::new(0.0, 64.0, 0.0), 10.0, 42)
                .is_empty()
        );
        // A spectator cannot be picked.
        assert!(!e.can_be_picked(e.get(42).unwrap(), &Tags::default()));
        assert_eq!(
            e.players().map(|entity| entity.id).collect::<Vec<_>>(),
            [42]
        );
    }

    #[test]
    fn player_entity_without_player_list_metadata_is_still_queryable() {
        let mut entities = Entities::default();
        add(&mut entities, 7, "minecraft:player", [2.0, 64.0, 0.0]);
        add(&mut entities, 8, "minecraft:zombie", [1.0, 64.0, 0.0]);

        let players: Vec<_> = entities.players().collect();
        assert_eq!(players.len(), 1);
        assert_eq!(players[0].id, 7);

        let nearby = entities.players_near(Vec3::new(0.0, 64.0, 0.0), 10.0, 1);
        assert_eq!(nearby.len(), 1);
        assert!(nearby[0].name.is_empty());
        assert!(nearby[0].info.is_none());
    }

    /// A player (update interval 2) moved two blocks: the client gets there
    /// over the following ticks, not at once, and ends exactly on target.
    #[test]
    fn living_entities_glide_to_the_servers_position() {
        let mut e = Entities::default();
        add(&mut e, 7, "minecraft:player", [5.0, 64.0, 0.0]);
        mv(&mut e, 7, [-8192, 0, 0]);
        assert_eq!(e.get(7).unwrap().pos.x, 5.0);
        // startInterpolating sets currentStepTicks to 1 of the step's 2.
        e.tick(true, 1.0, None);
        assert_eq!(e.get(7).unwrap().pos.x, 4.0);
        e.tick(true, 1.0, None);
        assert_eq!(e.get(7).unwrap().pos.x, 3.0);
        e.tick(true, 1.0, None);
        assert_eq!(e.get(7).unwrap().pos.x, 3.0);
        // The next delta is relative to the server's position.
        mv(&mut e, 7, [4096, 0, 0]);
        e.tick(true, 1.0, None);
        e.tick(true, 1.0, None);
        assert_eq!(e.get(7).unwrap().pos.x, 4.0);
    }

    /// Boats use the three-step linear handler; items snap.
    #[test]
    fn linear_and_snapping_entities() {
        let mut e = Entities::default();
        add(&mut e, 1, "minecraft:oak_boat", [0.0, 64.0, 0.0]);
        add(&mut e, 2, "minecraft:item", [0.0, 64.0, 0.0]);
        mv(&mut e, 1, [3 * 4096, 0, 0]);
        mv(&mut e, 2, [3 * 4096, 0, 0]);
        assert_eq!(e.get(2).unwrap().pos.x, 3.0);
        let mut seen = Vec::new();
        for _ in 0..4 {
            e.tick(true, 1.0, None);
            seen.push(e.get(1).unwrap().pos.x);
        }
        assert_eq!(seen, [1.0, 2.0, 3.0, 3.0]);
    }

    #[test]
    fn baby_entity_data_uses_vanilla_boxes() {
        let mut e = Entities::default();

        add(&mut e, 1, "minecraft:chicken", [0.0; 3]);
        set_bool(&mut e, 1, 16, true);
        assert_dims(&e, 1, (0.3, 0.4));

        add(&mut e, 2, "minecraft:cow", [0.0; 3]);
        set_bool(&mut e, 2, 16, true);
        assert_dims(&e, 2, (0.45, 0.7));

        add(&mut e, 3, "minecraft:horse", [0.0; 3]);
        set_bool(&mut e, 3, 16, true);
        assert_dims(&e, 3, (1.3964844 * 0.7, 1.6 * 0.7));

        add(&mut e, 4, "minecraft:armadillo", [0.0; 3]);
        set_bool(&mut e, 4, 16, true);
        assert_dims(&e, 4, (0.7 * 0.6, 0.65 * 0.6));

        add(&mut e, 5, "minecraft:zombie", [0.0; 3]);
        set_bool(&mut e, 5, 16, true);
        assert_dims(&e, 5, (0.49, 0.98));

        add(&mut e, 6, "minecraft:piglin", [0.0; 3]);
        set_bool(&mut e, 6, 17, true);
        assert_dims(&e, 6, (0.49, 0.98));

        add(&mut e, 7, "minecraft:zoglin", [0.0; 3]);
        set_bool(&mut e, 7, 16, true);
        assert_dims(&e, 7, (0.75, 0.85));

        add(&mut e, 8, "minecraft:happy_ghast", [0.0; 3]);
        set_bool(&mut e, 8, 16, true);
        assert_dims(&e, 8, (0.95, 0.95));

        add(&mut e, 9, "minecraft:turtle", [0.0; 3]);
        set_bool(&mut e, 9, 16, true);
        assert_dims(&e, 9, (1.2 * 0.3, 0.4 * 0.3));

        // The scale attribute applies to the baby box, not instead of it.
        e.set_scale(2, 2.0);
        assert_dims(&e, 2, (0.9, 1.4));
    }

    #[test]
    fn cube_mobs_fish_and_phantoms_use_entity_data_sizes() {
        let mut e = Entities::default();

        add(&mut e, 1, "minecraft:slime", [0.0; 3]);
        assert_dims(&e, 1, (0.52, 0.52));
        set_int(&mut e, 1, 18, 4);
        assert_dims(&e, 1, (0.52 * 4.0, 0.52 * 4.0));

        add(&mut e, 2, "minecraft:pufferfish", [0.0; 3]);
        assert_dims(&e, 2, (0.7 * 0.5, 0.7 * 0.5));
        set_int(&mut e, 2, 17, 2);
        assert_dims(&e, 2, (0.7, 0.7));
        set_int(&mut e, 2, 17, 1);
        assert_dims(&e, 2, (0.7 * 0.7, 0.7 * 0.7));

        add(&mut e, 3, "minecraft:salmon", [0.0; 3]);
        set_int(&mut e, 3, 17, 0);
        assert_dims(&e, 3, (0.7 * 0.5, 0.4 * 0.5));
        set_int(&mut e, 3, 17, 2);
        assert_dims(&e, 3, (0.7 * 1.5, 0.4 * 1.5));

        add(&mut e, 4, "minecraft:phantom", [0.0; 3]);
        set_int(&mut e, 4, 16, 2);
        assert_dims(&e, 4, (0.9 * 1.3, 0.5 * 1.3));
    }

    #[test]
    fn pose_and_state_change_living_boxes() {
        let mut e = Entities::default();

        add(&mut e, 1, "minecraft:camel", [0.0; 3]);
        set_bool(&mut e, 1, 16, true);
        assert_dims(&e, 1, (0.95, 1.4));
        set_pose(&mut e, 1, pose::SITTING);
        assert_dims(&e, 1, (0.95, 0.425));

        add(&mut e, 2, "minecraft:goat", [0.0; 3]);
        set_bool(&mut e, 2, 16, true);
        assert_dims(&e, 2, (0.45, 0.65));
        set_pose(&mut e, 2, pose::LONG_JUMPING);
        assert_dims(&e, 2, (0.45 * 0.7, 0.65 * 0.7));

        add(&mut e, 3, "minecraft:sniffer", [0.0; 3]);
        set_varint(&mut e, 3, 18, 35, 5);
        assert_dims(&e, 3, (1.9, 1.35));
        set_bool(&mut e, 3, 16, true);
        assert_dims(&e, 3, (1.9 * 0.5, (1.75 - 0.4) * 0.5));

        add(&mut e, 4, "minecraft:warden", [0.0; 3]);
        set_pose(&mut e, 4, pose::DIGGING);
        assert_dims(&e, 4, (0.9, 1.0));
        set_pose(&mut e, 4, pose::STANDING);
        assert_dims(&e, 4, (0.9, 2.9));
    }

    #[test]
    fn shulkers_open_toward_the_face_opposite_their_attachment() {
        let mut e = Entities::default();

        add(&mut e, 1, "minecraft:shulker", [0.0, 64.0, 0.0]);
        add(&mut e, 2, "minecraft:shulker", [0.0, 64.0, 0.0]);
        set_varint(&mut e, 1, 16, 12, 0); // attached to the floor
        set_varint(&mut e, 2, 16, 12, 2); // attached to the north wall
        set_byte(&mut e, 1, 17, 100);
        set_byte(&mut e, 2, 17, 100);
        for _ in 0..20 {
            e.tick(true, 1.0, None);
        }

        assert_dims(&e, 1, (1.0, 2.0));
        let (min, max) = e.get(1).unwrap().bounding_box();
        assert_eq!(min, [-0.5, 64.0, -0.5]);
        assert_eq!(max, [0.5, 66.0, 0.5]);

        assert_dims(&e, 2, (1.0, 1.0));
        let (min, max) = e.get(2).unwrap().bounding_box();
        assert_eq!(min, [-0.5, 64.0, -0.5]);
        assert_eq!(max, [0.5, 65.0, 1.5]);
    }

    #[test]
    fn entity_data_sets_pose_and_size() {
        let mut e = Entities::default();
        add(&mut e, 7, "minecraft:player", [0.0, 64.0, 0.0]);
        assert_eq!(e.get(7).unwrap().dimensions(), (0.6, 1.8));
        // Flags (byte), a custom name (optional component: absent), pose
        // crouching, health.
        let data = [
            0u8, 0, 0x02, 2, 6, 0, 6, 20, 5, 9, 3, 0x41, 0x20, 0, 0, 0xff,
        ];
        e.set_entity_data(7, &data).unwrap();
        let player = e.get(7).unwrap();
        assert_eq!(
            (player.flags, player.pose, player.health),
            (2, pose::CROUCHING, Some(10.0))
        );
        assert_eq!(player.dimensions(), (0.6, 1.5));
        let (min, max) = player.bounding_box();
        assert_eq!((min[0], max[1]), (-(0.3f32 as f64), 64.0 + 1.5));
        e.set_scale(7, 2.0);
        assert_eq!(e.get(7).unwrap().dimensions(), (1.2, 3.0));
    }

    #[test]
    fn entity_anchors_use_pose_and_scale_eye_heights() {
        let mut e = Entities::default();
        add(&mut e, 1, "minecraft:zombie", [2.0, 64.0, -1.0]);
        let zombie = e.get(1).unwrap();
        assert_eq!(zombie.anchor_position(0), Vec3::new(2.0, 64.0, -1.0));
        assert!((zombie.anchor_position(1).y - (64.0 + 1.74)).abs() < 1e-6);

        // Baby zombies have their own dimensions and eye height.
        set_bool(&mut e, 1, 16, true);
        assert!((e.get(1).unwrap().anchor_position(1).y - (64.0 + 0.775)).abs() < 1e-6);

        // Cows and mooshrooms override AbstractCow's baby eye height.
        add(&mut e, 2, "minecraft:cow", [0.0, 64.0, 0.0]);
        add(&mut e, 3, "minecraft:mooshroom", [0.0, 64.0, 0.0]);
        set_bool(&mut e, 2, 16, true);
        set_bool(&mut e, 3, 16, true);
        assert!((e.get(2).unwrap().anchor_position(1).y - (64.0 + 0.69)).abs() < 1e-6);
        assert!((e.get(3).unwrap().anchor_position(1).y - (64.0 + 0.69)).abs() < 1e-6);

        add(&mut e, 7, "minecraft:player", [0.0, 64.0, 0.0]);
        set_pose(&mut e, 7, pose::CROUCHING);
        assert!((e.get(7).unwrap().anchor_position(1).y - (64.0 + 1.27)).abs() < 1e-6);
        e.set_scale(7, 2.0);
        assert!((e.get(7).unwrap().anchor_position(1).y - (64.0 + 2.54)).abs() < 1e-6);

        // Sleeping dimensions and eye height are fixed.
        set_pose(&mut e, 7, pose::SLEEPING);
        assert!((e.get(7).unwrap().anchor_position(1).y - (64.0 + 0.2)).abs() < 1e-6);
    }

    #[test]
    fn item_frames_and_interactions_have_their_own_boxes() {
        let mut e = Entities::default();
        // Hanging direction NORTH (2) comes in the add packet.
        add_with_data(&mut e, 7, "minecraft:item_frame", [1.0, 64.0, 0.0], 2);
        let frame = e.get(7).unwrap();
        assert!(frame.is_pickable(&Tags::default()));
        assert_eq!(frame.dimensions(), (0.75, 0.75));
        assert_eq!(frame.pos, Vec3::new(1.5, 64.5, 0.96875));
        let (min, max) = frame.bounding_box();
        assert_eq!(min, [1.125, 64.125, 0.9375]);
        assert_eq!(max, [1.875, 64.875, 1.0]);

        // A later direction update moves the box to the SOUTH wall.
        e.set_entity_data(7, &[8, 12, 3, 0xff]).unwrap();
        let frame = e.get(7).unwrap();
        assert_eq!(frame.pos, Vec3::new(1.5, 64.5, 0.03125));
        let (min, max) = frame.bounding_box();
        assert_eq!(min, [1.125, 64.125, 0.0]);
        assert_eq!(max, [1.875, 64.875, 0.0625]);

        // A filled map makes the frame a full block square.
        let map = ItemData::get().item_id("minecraft:filled_map").unwrap();
        let mut data = vec![9u8, 7];
        VarInt(1).encode(&mut data);
        VarInt(map as i32).encode(&mut data);
        data.extend_from_slice(&[0, 0, 0xff]);
        e.set_entity_data(7, &data).unwrap();
        let frame = e.get(7).unwrap();
        assert_eq!(frame.dimensions(), (1.0, 1.0));
        let (min, max) = frame.bounding_box();
        assert_eq!(min, [1.0, 64.0, 0.0]);
        assert_eq!(max, [2.0, 65.0, 0.0625]);

        // An interaction entity's width and height are entity data.
        add(&mut e, 8, "minecraft:interaction", [1.0, 64.0, 0.0]);
        let mut data = vec![8u8, 3];
        2.0f32.encode(&mut data);
        data.extend_from_slice(&[9, 3]);
        3.0f32.encode(&mut data);
        data.push(0xff);
        e.set_entity_data(8, &data).unwrap();
        let interaction = e.get(8).unwrap();
        assert!(interaction.is_pickable(&Tags::default()));
        assert_eq!(interaction.dimensions(), (2.0, 3.0));
        assert_eq!(interaction.bounding_box().0, [0.0, 64.0, -1.0]);
        assert_eq!(interaction.bounding_box().1, [2.0, 67.0, 1.0]);
    }

    #[test]
    fn painting_boxes_follow_the_variant_and_can_be_picked() {
        let mut e = Entities::default();
        e.set_painting_variants(vec![(4, 3)]);
        add_with_data(&mut e, 7, "minecraft:painting", [1.0, 64.0, 1.0], 3);
        // Registry holder 1 means registry ID 0: the 4x3 painting above.
        e.set_entity_data(7, &[9, 34, 1, 0xff]).unwrap();

        let painting = e.get(7).unwrap();
        assert!(painting.is_pickable(&Tags::default()));
        assert_eq!(painting.pos, Vec3::new(2.0, 64.5, 1.03125));
        let (min, max) = painting.bounding_box();
        assert_eq!(min, [0.0, 63.0, 1.0]);
        assert_eq!(max, [4.0, 66.0, 1.0625]);

        let tags = Tags::default();
        let hit = e
            .pick(EntityPick {
                except: 1,
                from: [2.0, 64.5, 0.0],
                to: [2.0, 64.5, 2.0],
                search: ([-10.0; 3], [100.0; 3]),
                max_distance_sq: 25.0,
                tags: &tags,
                root_vehicle: None,
            })
            .unwrap();
        assert_eq!(
            hit,
            EntityHit {
                id: 7,
                location: [2.0, 64.5, 1.0],
            }
        );

        // An inline holder carries its dimensions directly. The text
        // components after the asset ID are not needed for the box.
        add_with_data(&mut e, 8, "minecraft:painting", [5.0, 64.0, 1.0], 3);
        let mut data = vec![9u8, 34, 0, 2, 1, 14];
        data.extend_from_slice(b"minecraft:test");
        e.set_entity_data(8, &data).unwrap();
        let painting = e.get(8).unwrap();
        assert_eq!(painting.pos, Vec3::new(6.0, 64.5, 1.03125));
        let (min, max) = painting.bounding_box();
        assert_eq!(min, [5.0, 64.0, 1.0]);
        assert_eq!(max, [7.0, 65.0, 1.0625]);
    }

    #[test]
    fn firework_attachment_is_read_and_returned_on_tick() {
        let mut e = Entities::default();
        add(&mut e, 1, "minecraft:firework_rocket", [0.0, 64.0, 0.0]);
        add(&mut e, 7, "minecraft:player", [0.0, 64.0, 0.0]);

        let mut data = vec![9u8, 19, 1];
        VarInt(7).encode(&mut data);
        data.push(0xff);
        e.set_entity_data(1, &data).unwrap();
        assert_eq!(e.tick(true, 1.0, None), [7]);

        // Clearing the optional int stops the boost.
        e.set_entity_data(1, &[9, 19, 0, 0xff]).unwrap();
        assert!(e.tick(true, 1.0, None).is_empty());
    }

    #[test]
    fn crosshair_pick() {
        let mut e = Entities::default();
        let tags = Tags::default();
        add(&mut e, 7, "minecraft:zombie", [3.0, 64.0, 0.0]);
        add(&mut e, 8, "minecraft:zombie", [5.0, 64.0, 0.0]);
        add(&mut e, 9, "minecraft:item", [1.5, 65.0, 0.0]);
        add(&mut e, 10, "minecraft:arrow", [2.0, 65.0, 0.0]);
        let search = ([-10.0; 3], [100.0; 3]);
        let from = [0.0, 65.0, 0.0];
        // Items and (untagged) arrows are passed through; the nearer zombie
        // is hit on its near face.
        let hit = e
            .pick(EntityPick {
                except: 1,
                from,
                to: [6.0, 65.0, 0.0],
                search,
                max_distance_sq: 36.0,
                tags: &tags,
                root_vehicle: None,
            })
            .unwrap();
        assert_eq!(hit.id, 7);
        assert_eq!(hit.location, [3.0 - 0.3f32 as f64, 65.0, 0.0]);
        // Not beyond the distance limit, and never the player itself.
        assert!(
            e.pick(EntityPick {
                except: 1,
                from,
                to: [6.0, 65.0, 0.0],
                search,
                max_distance_sq: 4.0,
                tags: &tags,
                root_vehicle: None,
            })
            .is_none()
        );
        assert_eq!(
            e.pick(EntityPick {
                except: 7,
                from,
                to: [6.0, 65.0, 0.0],
                search,
                max_distance_sq: 36.0,
                tags: &tags,
                root_vehicle: None,
            })
            .unwrap()
            .id,
            8
        );
        // From inside a box: that entity, at the eye. (Vanilla lets a later
        // entity further along the ray replace it, so keep the ray short.)
        let inside = e
            .pick(EntityPick {
                except: 1,
                from: [3.0, 65.0, 0.0],
                to: [3.2, 65.0, 0.0],
                search,
                max_distance_sq: 36.0,
                tags: &tags,
                root_vehicle: None,
            })
            .unwrap();
        assert_eq!((inside.id, inside.location), (7, [3.0, 65.0, 0.0]));
        // What the client counts as a landed hit.
        assert!(!e.get(7).unwrap().hurt_client());
        assert!(e.get(7).unwrap().is_attackable(&tags));
        assert!(!e.get(9).unwrap().is_attackable(&tags));
    }

    /// `ProjectileUtil.getEntityHitResult`: an entity sharing the
    /// projectile's root vehicle never becomes the nearest hit.
    #[test]
    fn an_entity_sharing_the_root_vehicle_is_not_picked() {
        let mut e = Entities::default();
        let tags = Tags::default();
        // A tall enough "vehicle" that the eye is outside its box, so the
        // segment clip decides rather than the eye-inside rule.
        add(&mut e, 2, "minecraft:horse", [1.0, 64.0, 0.0]);
        add(&mut e, 7, "minecraft:zombie", [3.0, 64.0, 0.0]);
        let search = ([-10.0; 3], [100.0; 3]);
        let from = [0.0, 65.0, 0.0];

        let hit = e
            .pick(EntityPick {
                except: 1,
                from,
                to: [6.0, 65.0, 0.0],
                search,
                max_distance_sq: 36.0,
                tags: &tags,
                root_vehicle: Some(2),
            })
            .unwrap();
        assert_eq!(hit.id, 7, "the ridden horse must not be picked");

        let hit = e
            .pick(EntityPick {
                except: 1,
                from,
                to: [6.0, 65.0, 0.0],
                search,
                max_distance_sq: 36.0,
                tags: &tags,
                root_vehicle: None,
            })
            .unwrap();
        assert_eq!(hit.id, 2, "with no root vehicle the nearer horse wins");
    }

    /// `ClientLevel.tickEntities`: a frozen level still ticks players and
    /// the vehicles they ride, but holds every other entity.
    #[test]
    fn a_frozen_tick_skips_remote_entities_but_not_players() {
        let mut e = Entities::default();
        add(&mut e, 7, "minecraft:player", [5.0, 64.0, 0.0]);
        add(&mut e, 8, "minecraft:zombie", [5.0, 64.0, 0.0]);
        mv(&mut e, 7, [-8192, 0, 0]);
        mv(&mut e, 8, [-8192, 0, 0]);

        e.tick(false, 1.0, None);
        assert_eq!(e.get(7).unwrap().pos.x, 4.0, "players interpolate");
        assert_eq!(e.get(8).unwrap().pos.x, 5.0, "mobs hold while frozen");

        // A vehicle the player rides is not frozen either.
        e.tick(false, 1.0, Some(8));
        assert!(
            e.get(8).unwrap().pos.x < 5.0,
            "the ridden vehicle resumes interpolating"
        );
    }

    /// `HappyGhast.canBeCollidedWith`: adults are solid when stood on or
    /// once landed; babies are never solid.
    #[test]
    fn a_landed_happy_ghast_becomes_solid() {
        let mut e = Entities::default();
        add(&mut e, 1, "minecraft:happy_ghast", [0.0, 64.0, 0.0]);
        assert!(e.collision_boxes(64.0).is_empty());
        assert_eq!(e.collision_boxes(70.0).len(), 1, "stood on");

        set_bool(&mut e, 1, 16, true);
        assert!(e.collision_boxes(70.0).is_empty(), "a baby never collides");
        set_bool(&mut e, 1, 16, false);

        // `staysStill` (HappyGhast.STAYS_STILL = 19) makes it solid.
        set_bool(&mut e, 1, 19, true);
        assert_eq!(e.collision_boxes(64.0).len(), 1, "landed ghast");
    }

    /// `EnderDragon`'s parts are client-made: the client creates them from
    /// the dragon, `EnderDragon.aiStep` places them from the flight history,
    /// and `Level.getEntities` appends them for picking.
    #[test]
    fn dragon_parts_follow_the_dragon_and_are_pickable() {
        let mut e = Entities::default();
        add(&mut e, 10, "minecraft:ender_dragon", [0.0, 64.0, 0.0]);
        // Created with the dragon, and at the origin until the first aiStep.
        assert_eq!(
            e.dragon_parts.iter().map(|p| p.id).collect::<Vec<_>>(),
            [11, 12, 13, 14, 15, 16, 17, 18]
        );
        assert!(e.dragon_parts.iter().all(|part| part.pos == Vec3::ZERO));

        e.tick(true, 1.0, None);
        let close = |a: Vec3, b: Vec3| {
            (a.x - b.x).abs() < 1.0e-9 && (a.y - b.y).abs() < 1.0e-9 && (a.z - b.z).abs() < 1.0e-9
        };
        fn at(e: &Entities, id: i32) -> Vec3 {
            e.dragon_parts
                .iter()
                .find(|part| part.id == id)
                .unwrap()
                .pos
        }
        // Flying level, yaw 0: the parts sit where aiStep puts them.
        assert!(close(at(&e, 11), Vec3::new(0.0, 64.0, -6.5)), "head");
        assert!(close(at(&e, 12), Vec3::new(0.0, 64.0, -5.5)), "neck");
        assert!(close(at(&e, 13), Vec3::new(0.0, 64.0, -0.5)), "body");
        assert!(close(at(&e, 14), Vec3::new(0.0, 65.5, 3.5)), "tail 1");
        assert!(close(at(&e, 15), Vec3::new(0.0, 65.5, 5.5)), "tail 2");
        assert!(close(at(&e, 16), Vec3::new(0.0, 65.5, 7.5)), "tail 3");
        assert!(close(at(&e, 17), Vec3::new(4.5, 66.0, 0.0)), "wing 1");
        assert!(close(at(&e, 18), Vec3::new(-4.5, 66.0, 0.0)), "wing 2");

        // The dragon itself is not pickable, its parts are, and a click
        // reports the part's own id.
        let tags = Tags::default();
        let pick = |e: &Entities| {
            e.pick(EntityPick {
                except: 1,
                from: [0.0, 64.5, -20.0],
                to: [0.0, 64.5, 10.0],
                search: ([-8.0, 60.0, -25.0], [8.0, 70.0, 15.0]),
                max_distance_sq: 1000.0,
                tags: &tags,
                root_vehicle: None,
            })
        };
        assert_eq!(pick(&e).map(|hit| hit.id), Some(11), "the head");

        // A tick later, one block higher: the head offset comes from the
        // history (the height five samples back), not from the new position.
        e.by_id.get_mut(&10).unwrap().pos.y = 65.0;
        e.tick(true, 1.0, None);
        assert!(
            close(at(&e, 11), Vec3::new(0.0, 64.0, -6.5)),
            "the head trails the climb"
        );
    }

    #[test]
    fn dragon_parts_are_dropped_with_their_dragon() {
        let mut e = Entities::default();
        add(&mut e, 10, "minecraft:ender_dragon", [0.0, 64.0, 0.0]);
        e.tick(true, 1.0, None);
        assert_eq!(e.dragon_parts.len(), 8);

        let mut body = Vec::new();
        VarInt(1).encode(&mut body);
        VarInt(10).encode(&mut body);
        e.remove_entities(&body).unwrap();
        assert!(e.dragon_parts.is_empty());

        let tags = Tags::default();
        assert!(
            e.pick(EntityPick {
                except: 1,
                from: [0.0, 64.5, -20.0],
                to: [0.0, 64.5, 10.0],
                search: ([-8.0, 60.0, -25.0], [8.0, 70.0, 15.0]),
                max_distance_sq: 1000.0,
                tags: &tags,
                root_vehicle: None,
            })
            .is_none()
        );
    }

    /// `PlayerInfo.initializeChatSession`: when Mojang's service keys are
    /// available, a chat session whose key they did not sign is dropped.
    #[test]
    fn a_chat_session_key_must_be_signed_by_mojang() {
        use rsa::pkcs1v15::SigningKey;
        use rsa::pkcs8::EncodePublicKey;
        use rsa::signature::{SignatureEncoding, Signer};

        let der = |key: &rsa::RsaPrivateKey| {
            key.to_public_key()
                .to_public_key_der()
                .unwrap()
                .as_bytes()
                .to_vec()
        };
        let service = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 1024).unwrap();
        let keys = rapidbot_auth::ServicesKeySet::from_der_keys(&[der(&service)]);

        let profile = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 1024).unwrap();
        let profile_der = der(&profile);
        let uuid = Uuid::from_u128(42);
        let expires = 1_700_000_000_000i64;
        let mut payload = uuid.as_bytes().to_vec();
        payload.extend_from_slice(&expires.to_be_bytes());
        payload.extend_from_slice(&profile_der);
        let signature = SigningKey::<sha1::Sha1>::new(service)
            .sign(&payload)
            .to_vec();

        let body = |profile_der: &[u8], signature: &[u8]| {
            let mut info = vec![2u8, 1];
            uuid.encode(&mut info);
            info.push(1);
            Uuid::from_u128(99).encode(&mut info);
            expires.encode(&mut info);
            ByteArray(profile_der.to_vec()).encode(&mut info);
            ByteArray(signature.to_vec()).encode(&mut info);
            info
        };

        let mut e = Entities::default();
        e.player_info_update(&body(&profile_der, &signature), Some(&keys))
            .unwrap();
        assert!(
            e.player_info(&uuid).unwrap().chat_session.is_some(),
            "Mojang signed this key"
        );

        // A key the signature does not cover is not accepted.
        let mut e = Entities::default();
        e.player_info_update(&body(&[9, 9, 9], &signature), Some(&keys))
            .unwrap();
        assert!(e.player_info(&uuid).unwrap().chat_session.is_none());

        // Without a key set there is nothing to check against.
        let mut e = Entities::default();
        e.player_info_update(&body(&[9, 9, 9], &signature), None)
            .unwrap();
        assert!(e.player_info(&uuid).unwrap().chat_session.is_some());
    }

    /// `ClientboundSetEquipmentPacket`: a slot byte's high bit chains the
    /// next pair, and an empty stack clears a slot.
    #[test]
    fn equipment_packets_fill_and_clear_entity_slots() {
        let mut e = Entities::default();
        add(&mut e, 7, "minecraft:zombie", [0.0, 64.0, 0.0]);
        // Main hand (ordinal 0, more follows) then body (ordinal 6).
        let body = [7, 0x80, 1, 5, 0, 0, 6, 1, 9, 0, 0];
        e.set_equipment(&body).unwrap();
        let equipment = e.get(7).unwrap().equipment();
        assert_eq!(equipment.main_hand.as_ref().unwrap().item, 5);
        assert_eq!(equipment.body.as_ref().unwrap().item, 9);
        assert!(equipment.off_hand.is_none());
        assert!(equipment.head.is_none());

        // A zero count is the empty stack.
        e.set_equipment(&[7, 0, 0, 0]).unwrap();
        assert!(e.get(7).unwrap().equipment().main_hand.is_none());

        // Equipment for an entity the client does not have is ignored, but
        // an unknown slot fails while the packet is decoded.
        assert!(e.set_equipment(&[99, 0, 1, 5, 0, 0]).is_ok());
        assert!(e.set_equipment(&[7, 8, 1, 5, 0, 0]).is_err());
        assert!(e.set_equipment(&[99, 8, 1, 5, 0, 0]).is_err());
    }

    /// `ProjectileUtil.getEntityHitResult`: an entity whose box contains the
    /// eyes is picked by default, but a sulfur cube with something in its
    /// body slot reports `canBePickedFromInside` false.
    #[test]
    fn a_sulfur_cube_with_a_body_item_cannot_be_picked_from_inside() {
        let mut e = Entities::default();
        let tags = Tags::default();
        add(&mut e, 7, "minecraft:sulfur_cube", [0.0, 64.0, 0.0]);
        // A cube large enough to close around the player's eyes.
        e.by_id.get_mut(&7).unwrap().scale = 4.0;
        let pick = |e: &Entities| {
            e.pick(EntityPick {
                except: 1,
                from: [0.0, 64.5, 0.0],
                to: [0.0, 64.5, 1.0],
                search: ([-4.0, 60.0, -4.0], [4.0, 68.0, 4.0]),
                max_distance_sq: 25.0,
                tags: &tags,
                root_vehicle: None,
            })
        };
        assert_eq!(
            pick(&e).map(|hit| hit.id),
            Some(7),
            "an empty cube is picked from inside"
        );

        // Body slot 6 with one item: hasBodyItem, so not pickable from inside.
        e.set_equipment(&[7, 6, 1, 5, 0, 0]).unwrap();
        assert!(pick(&e).is_none());
    }

    /// Two entities the ray hits at exactly the same distance: vanilla keeps
    /// the one its section holds first, which is the one the client heard of
    /// first. Sorting by ID would report 7 here.
    #[test]
    fn a_tie_is_broken_by_the_order_entities_arrived() {
        let mut e = Entities::default();
        let tags = Tags::default();
        add(&mut e, 9, "minecraft:zombie", [0.0, 64.0, 2.0]);
        add(&mut e, 7, "minecraft:zombie", [0.0, 64.0, 2.0]);
        let hit = e.pick(EntityPick {
            except: 1,
            from: [0.0, 64.5, 0.0],
            to: [0.0, 64.5, 4.0],
            search: ([-1.0, 63.0, -1.0], [1.0, 66.0, 5.0]),
            max_distance_sq: 25.0,
            tags: &tags,
            root_vehicle: None,
        });
        assert_eq!(
            hit.map(|hit| hit.id),
            Some(9),
            "the one the client learned of first, not the lower ID"
        );

        // The nearer one still wins, whatever the order.
        add(&mut e, 5, "minecraft:zombie", [0.0, 64.0, 1.0]);
        let hit = e.pick(EntityPick {
            except: 1,
            from: [0.0, 64.5, 0.0],
            to: [0.0, 64.5, 4.0],
            search: ([-1.0, 63.0, -1.0], [1.0, 66.0, 5.0]),
            max_distance_sq: 25.0,
            tags: &tags,
            root_vehicle: None,
        });
        assert_eq!(hit.map(|hit| hit.id), Some(5));
    }
}
