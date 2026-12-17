//! Play state (`ClientPacketListener`), main-thread half.

use rand::Rng;
use rapidbot_auth::ChatKeys;
use rapidbot_buf::{ByteArray, Decode, Identifier, VarInt};
use rapidbot_physics::attributes::{BLOCK_INTERACTION_RANGE, Operation};
use rapidbot_physics::boat::{Boat, BoatInput};
use rapidbot_physics::math::Vec3;
use rapidbot_protocol::ids::play::clientbound as ids;
use rapidbot_protocol::packets::play::{
    CommonPlayerSpawnInfo, GameType, clientbound as cb, serverbound as sb,
};
use rapidbot_protocol::{Packet, RawPacket, State};
use rapidbot_world::chunk::Chunk;
use rapidbot_world::tags::Tags;
use rapidbot_world::{BiomeWeather, DimensionHeight, Registry, World};
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::{Game, LocalPlayer};
use crate::controller::SignEditor;
use crate::net::PacketSender;
use crate::{ChatKeySource, ClientError, SessionData, clock};

/// `LevelLoadTracker.CLIENT_WAIT_TIMEOUT_MS`.
const CLIENT_WAIT_TIMEOUT_MS: i64 = 30_000;

/// `AccountProfileKeyPairManager.MINIMUM_PROFILE_KEY_REFRESH_INTERVAL`: an
/// hour between chat key fetches, even if the pair says it is due sooner.
const CHAT_KEY_REFRESH_INTERVAL_MS: i64 = 3_600_000;

/// `Instant.now()` and `ProfileKeyPair.refreshedAfter` are Unix time.
/// [`clock::millis`] is modelled uptime, so it must not be compared with them.
fn wall_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// `LevelLoadTracker.ClientState`.
#[derive(Debug, Clone, Copy)]
enum LoadState {
    WaitingForServer {
        timeout_after: i64,
    },
    /// Waiting for the render section around the camera to be compiled.
    /// That needs the camera's chunk and its neighbours, then a frame or two
    /// on the render thread; `ready_in_frames` models the latter.
    WaitingForPlayerChunk {
        timeout_after: i64,
        ready_in_frames: Option<u32>,
        section_ready: bool,
    },
    Ready {
        ready_at: i64,
    },
}

pub(super) struct PlayState {
    pub player: LocalPlayer,
    pub game_type: GameType,
    pub world: World,
    pub entities: crate::entities::Entities,
    /// `AbstractBoat` the local player controls: when the server says the
    /// vehicle is locally authoritative and we are its first passenger, the
    /// client simulates it (`isLocalInstanceAuthoritative`).
    pub boat: Option<Boat>,
    /// The server's tags (the client uses these, not its built-in ones).
    pub tags: Tags,
    /// Size of `minecraft:worldgen/biome`, which fixes the width of global
    /// biome palettes in chunk data.
    biome_count: usize,
    /// The synced `minecraft:enchantment` ID of `minecraft:riptide`, which
    /// the riptide use and release prediction reads off the held trident.
    riptide: Option<u32>,
    /// `ClientPacketListener.enabledFeatures`: the feature flags the server
    /// announced at configuration. A block requiring anything else cannot be
    /// used.
    features: Vec<Identifier>,
    load: Option<LoadState>,
    pub client_loaded: bool,
    /// `ClientPacketListener.enforcesSecureChat`: reject messages whose
    /// sender has no chat session when the server enforces secure profiles.
    enforces_secure_chat: bool,
    /// `deathTime`: ticks since dying. At 20 the player entity is removed
    /// and stops ticking; the death screen's buttons unlock at 20 too.
    pub death_time: u32,
    /// Ticks until the "Respawn" click.
    pub respawn_in: Option<u32>,
    dimension: String,
    /// `keyPairFuture`: set on an online-mode login when the account has
    /// chat keys, sent (as `setKeyPair` does) on the next listener tick.
    pending_chat_session: Option<sb::ChatSessionUpdate>,
    /// The profile a chat session was announced for; `None` keeps the key
    /// pair manager idle (offline mode, or no keys).
    chat_profile: Option<Uuid>,
    /// `nextProfileKeyRefreshTime` (Unix ms): an hour after the keys were
    /// prepared before another pair is fetched.
    chat_key_refresh_at: i64,
    /// The announced pair's `refreshed_after` (Unix ms): `dueRefresh`.
    chat_key_refreshed_after: i64,
    /// A fetch is running on the runtime.
    chat_key_refresh_pending: bool,
    /// Signed-chat bookkeeping (`lastSeenMessages`, `messageSignatureCache`,
    /// `signedMessageEncoder`).
    chat: crate::chat::ChatState,
    /// The server's command tree, for telling which commands get signed.
    commands: crate::commands::CommandTree,
    pub inventory: crate::inventory::Inventory,
    pub sign_editor: Option<SignEditor>,
    /// `MultiPlayerGameMode.carriedIndex`: the selected slot the server
    /// knows about.
    carried_index: u8,
    pub game_mode: crate::interact::GameMode,
    /// `ClientLevel.tickRateManager`: gates level and entity ticks, and
    /// speeds up stepped interpolation on a fast server.
    pub tick_rate: super::TickRateManager,
}

impl PlayState {
    fn new(
        login: &cb::Login,
        chat_keys: Option<&rapidbot_auth::ChatKeys>,
        session: &SessionData,
    ) -> Self {
        // handleLogin: `if (packet.onlineMode()) this.prepareKeyPair();`
        let mut chat = crate::chat::ChatState::new();
        let pending_chat_session = chat_keys.filter(|_| login.online_mode).and_then(|keys| {
            let profile = session.profile.as_ref()?.id;
            let session_id = chat
                .start_session(profile, &keys.private_key_pem)
                .or_else(|| {
                    warn!("could not read the chat signing key; chat will be unsigned");
                    None
                })?;
            Some(sb::ChatSessionUpdate {
                session_id,
                expires_at: keys.expires_at,
                public_key: ByteArray(keys.public_key_der.clone()),
                key_signature: ByteArray(keys.signature_v2.clone()),
            })
        });
        let mut tags = Tags::default();
        for payload in &session.tags {
            if let Err(e) = tags.apply(payload) {
                warn!("bad tags payload: {e}");
            }
        }
        let height = dimension_height(session, login.spawn.dimension_type);
        let mut player = LocalPlayer::new(login.player_id);
        player.physics.spectator = login.spawn.game_type == GameType::Spectator;
        player.physics.fast_lava = fast_lava(session, login.spawn.dimension_type);
        // `prepareKeyPair`: when the keys were announced, vanilla starts the
        // hourly refresh timer and remembers when the pair itself is due.
        let (chat_profile, chat_key_refresh_at, chat_key_refreshed_after) =
            match (&pending_chat_session, chat_keys) {
                (Some(_), Some(keys)) => (
                    session.profile.as_ref().map(|profile| profile.id),
                    wall_millis() + CHAT_KEY_REFRESH_INTERVAL_MS,
                    keys.refreshed_after,
                ),
                _ => (None, i64::MAX, i64::MAX),
            };
        let mut state = Self {
            player,
            game_type: login.spawn.game_type,
            world: World::new(height),
            boat: None,
            entities: Default::default(),
            tags,
            biome_count: registry_len(session, "minecraft:worldgen/biome"),
            riptide: registry_entry_id(session, "minecraft:enchantment", "minecraft:riptide"),
            features: session.enabled_features.clone(),
            load: None,
            client_loaded: false,
            enforces_secure_chat: login.enforces_secure_chat,
            death_time: 0,
            respawn_in: None,
            dimension: login.spawn.dimension.to_string(),
            pending_chat_session,
            chat_profile,
            chat_key_refresh_at,
            chat_key_refreshed_after,
            chat_key_refresh_pending: false,
            chat,
            commands: Default::default(),
            inventory: Default::default(),
            sign_editor: None,
            carried_index: 0,
            game_mode: crate::interact::GameMode::new(),
            tick_rate: super::TickRateManager::default(),
        };
        state
            .entities
            .set_painting_variants(painting_variant_sizes(session));
        state.inventory.creative = state.game_type == GameType::Creative;
        // The precipitation half of `ClientLevel`: the biome registry's
        // climate fields, whether the dimension can have weather at all,
        // and the level's sea level for the snow line.
        state.world.biomes = biome_weather(session);
        state.world.can_have_weather =
            can_have_weather(session, login.spawn.dimension_type, &state.dimension);
        state.world.sea_level = login.spawn.sea_level;
        state.start_waiting_for_new_level();
        state
    }

    /// `ChatScreen.handleChatInput` for an already normalized line:
    /// `sendCommand` for a slash command, `sendChat` otherwise.
    pub fn send_chat_line(&mut self, line: &str, net: &PacketSender) {
        use crate::chat::Outgoing;
        let now = wall_millis();
        let outgoing = match line.strip_prefix('/') {
            Some(command) => {
                let signable = self.commands.signable_arguments(command);
                self.chat.command(command, &signable, now)
            }
            None => self.chat.chat(line, now),
        };
        debug!("chat sent: {line}");
        match outgoing {
            Outgoing::Chat(packet) => net.send(&packet),
            Outgoing::Command(packet) => net.send(&packet),
            Outgoing::SignedCommand(packet) => net.send(&packet),
        }
    }

    /// `ClientPacketListener.tick`'s `ProfileKeyPairManager` half: deliver a
    /// renewal that finished on the runtime, or start one when vanilla would.
    /// `shouldRefreshKeyPair` needs a finished future, the hourly minimum and
    /// `ProfileKeyPair.dueRefresh`; the future here is "nothing pending".
    pub fn poll_chat_keys(
        &mut self,
        net: &PacketSender,
        renewer: Option<&ChatKeySource>,
        results: &std::sync::mpsc::Receiver<Result<ChatKeys, String>>,
        requests: &std::sync::mpsc::Sender<Result<ChatKeys, String>>,
        runtime: &tokio::runtime::Handle,
    ) {
        while let Ok(result) = results.try_recv() {
            self.finish_chat_key_renewal(result, net);
        }
        let now = wall_millis();
        if !self.chat_keys_due(now) {
            return;
        }
        let Some(renewer) = renewer else { return };
        // `prepareKeyPair` starts the hourly wait before the fetch.
        self.chat_key_refresh_pending = true;
        self.chat_key_refresh_at = now + CHAT_KEY_REFRESH_INTERVAL_MS;
        let renewer = renewer.clone();
        let requests = requests.clone();
        runtime.spawn(async move {
            // A closed channel only means the connection is gone.
            let _ = requests.send(renewer.renew().await);
        });
    }

    /// `ProfileKeyPairManager.shouldRefreshKeyPair`.
    fn chat_keys_due(&self, now: i64) -> bool {
        self.chat_profile.is_some()
            && !self.chat_key_refresh_pending
            && now > self.chat_key_refresh_at
            && now > self.chat_key_refreshed_after
    }

    /// `setKeyPair` for a finished fetch: announce the new key pair with
    /// `chat_session_update`. A failed fetch keeps the current one, as
    /// vanilla does, and waits for the next hourly window.
    fn finish_chat_key_renewal(&mut self, result: Result<ChatKeys, String>, net: &PacketSender) {
        self.chat_key_refresh_pending = false;
        let keys = match result {
            Ok(keys) => keys,
            Err(e) => {
                warn!("could not renew chat keys: {e}");
                return;
            }
        };
        self.chat_key_refreshed_after = keys.refreshed_after;
        let Some(profile) = self.chat_profile else {
            return;
        };
        let Some(session_id) = self.chat.start_session(profile, &keys.private_key_pem) else {
            warn!("could not read the renewed chat signing key");
            return;
        };
        debug!("announcing renewed chat session");
        self.chat_key_refresh_at = wall_millis() + CHAT_KEY_REFRESH_INTERVAL_MS;
        net.send(&sb::ChatSessionUpdate {
            session_id,
            expires_at: keys.expires_at,
            public_key: ByteArray(keys.public_key_der),
            key_signature: ByteArray(keys.signature_v2),
        });
    }

    /// `AbstractBoat.tick` on the authoritative client, plus
    /// `LocalPlayer.rideTick`: the boat the local player controls is
    /// simulated here, its tracked entity follows the client's simulation so
    /// the rider's seat and `serverbound_vehicle` agree with it, and the
    /// paddle states go out every tick as the vanilla boat's client branch
    /// does. `net` is passed in because the game loop owns the sender.
    pub(super) fn tick_boat(&mut self, net: &PacketSender) {
        let Some(id) = self.player.riding_vehicle() else {
            self.boat = None;
            return;
        };
        if !self.player.vehicle_authoritative() {
            // A server-driven vehicle keeps its mirrored position.
            self.boat = None;
            return;
        }
        let Some(entity) = self.entities.get(id) else {
            self.boat = None;
            return;
        };
        if !entity.info().is("AbstractBoat") {
            self.boat = None;
            return;
        }
        let boat = self.boat.get_or_insert_with(|| Boat::new(entity.pos));
        // `LocalPlayer.rideTick`: the movement keys are the paddle input.
        let keys = &self.player.physics.held_keys;
        boat.input = BoatInput {
            left: keys.left,
            right: keys.right,
            up: keys.forward,
            down: keys.backward,
        };
        // The status, the float, the control, and the move.
        let colliders = self.entities.collision_boxes(boat.pos.y);
        let (left, right) = boat.tick(&self.world, Registry::get(), &colliders);
        net.send(&sb::PaddleBoat { left, right });
        // The tracked vehicle follows the client's simulation: the player's
        // seat and the `MoveVehicle` echo then describe the same state.
        self.entities
            .snap_vehicle(id, boat.pos, boat.y_rot, 0.0, boat.on_ground);
        self.player.sync_vehicle(&self.entities);
    }

    /// `startWaitingForNewLevel` → `LevelLoadTracker.startClientLoad`.
    fn start_waiting_for_new_level(&mut self) {
        self.load = Some(LoadState::WaitingForServer {
            timeout_after: clock::millis() + CLIENT_WAIT_TIMEOUT_MS,
        });
    }

    /// The level and player half of `handleRespawn`. Returns true when the
    /// dimension changed, which is when vanilla creates a new `ClientLevel`.
    /// `height` is the new dimension type's height range.
    fn apply_respawn(
        &mut self,
        spawn: &CommonPlayerSpawnInfo,
        data_to_keep: u8,
        height: DimensionHeight,
    ) -> bool {
        self.sign_editor = None;
        let dimension = spawn.dimension.to_string();
        let dimension_changed = dimension != self.dimension;
        if dimension_changed {
            // A new ClientLevel: chunks, entities and its tick rate manager
            // start over. Vanilla keeps the same MultiPlayerGameMode across
            // a respawn.
            self.world = World::new(height);
            // ClientPacketListener keeps its player list and chat sessions across levels.
            self.entities.clear_level();
            self.tick_rate = super::TickRateManager::default();
            self.dimension = dimension;
        }
        self.player = LocalPlayer::respawned(&self.player, data_to_keep);
        // A new LocalPlayer: empty inventory, slot 0, no screen. The server
        // sends the contents again.
        self.inventory = Default::default();
        self.game_type = spawn.game_type;
        self.inventory.creative = self.game_type == GameType::Creative;
        self.player.physics.spectator = self.game_type == GameType::Spectator;
        self.client_loaded = false;
        self.death_time = 0;
        self.respawn_in = None;
        self.start_waiting_for_new_level();
        dimension_changed
    }

    /// `ClientPacketListener.tick`: chat session, then level loading.
    /// Returns true on the tick the client becomes loaded.
    /// `Minecraft.pick` and the attack button's share of `handleKeybinds`.
    pub fn attack_button(
        &mut self,
        net: &PacketSender,
        clicks: u32,
        down: bool,
        hit: &crate::interact::Pick,
    ) {
        let riptide = self.riptide;
        let features = self.features.clone();
        let Self {
            player,
            world,
            inventory,
            entities,
            tags,
            game_mode,
            carried_index,
            game_type,
            ..
        } = self;
        let riding = player.is_riding();
        let mut hands = crate::interact::Hands {
            player: &mut player.physics,
            world,
            inventory,
            entities,
            tags,
            net,
            restricted: matches!(game_type, GameType::Spectator | GameType::Adventure),
            survival: *game_type != GameType::Creative,
            riptide,
            riding,
            features: &features,
        };
        let selected = inventory.selected;
        game_mode.attack_button(&mut hands, clicks, down, hit, |net| {
            // ensureHasSentCarriedItem()
            if selected != *carried_index {
                *carried_index = selected;
                net.send(&sb::SetCarriedItem {
                    slot: selected as i16,
                });
            }
        });
    }

    /// Right-clicks a block: `MultiPlayerGameMode.useItemOn`, including
    /// the local block prediction. The server answers with block updates,
    /// which the world applies when their acknowledgement arrives.
    pub fn use_block(&mut self, net: &PacketSender, hit: &rapidbot_world::raycast::BlockHit) {
        if self.game_type == GameType::Spectator {
            return;
        }
        let riptide = self.riptide;
        let features = self.features.clone();
        let Self {
            player,
            world,
            inventory,
            entities,
            tags,
            game_mode,
            game_type,
            ..
        } = self;
        let riding = player.is_riding();
        let mut hands = crate::interact::Hands {
            player: &mut player.physics,
            world,
            inventory,
            entities,
            tags,
            net,
            restricted: matches!(game_type, GameType::Spectator | GameType::Adventure),
            survival: *game_type != GameType::Creative,
            riptide,
            riding,
            features: &features,
        };
        game_mode.use_item_on(&mut hands, hit);
    }

    /// The use button: `Minecraft.startUseItem` plus `handleKeybinds`.
    /// `down` is the button, `clicked` a fresh press this tick.
    pub fn use_button(
        &mut self,
        net: &PacketSender,
        hit: &crate::interact::Pick,
        down: bool,
        clicked: bool,
    ) {
        let selected = self.inventory.selected;
        if selected != self.carried_index {
            // ensureHasSentCarriedItem()
            self.carried_index = selected;
            net.send(&sb::SetCarriedItem {
                slot: selected as i16,
            });
        }
        let riptide = self.riptide;
        let features = self.features.clone();
        let Self {
            player,
            world,
            inventory,
            entities,
            tags,
            game_mode,
            game_type,
            ..
        } = self;
        let riding = player.is_riding();
        let mut hands = crate::interact::Hands {
            player: &mut player.physics,
            world,
            inventory,
            entities,
            tags,
            net,
            restricted: matches!(game_type, GameType::Spectator | GameType::Adventure),
            survival: *game_type != GameType::Creative,
            riptide,
            riding,
            features: &features,
        };
        game_mode.use_button(&mut hands, hit, down, clicked);
    }

    pub fn listener_tick(&mut self, net: &PacketSender) -> bool {
        // gameMode.tick() starts with ensureHasSentCarriedItem().
        if self.inventory.selected != self.carried_index {
            self.carried_index = self.inventory.selected;
            net.send(&sb::SetCarriedItem {
                slot: self.carried_index as i16,
            });
        }
        if let Some(session) = self.pending_chat_session.take() {
            debug!("sending chat session");
            net.send(&session);
        }
        if let Some(editor) = self.sign_editor
            && !self.can_edit_sign(editor.pos)
        {
            self.sign_editor = None;
        }
        let Some(load) = self.load else { return false };
        let now = clock::millis();
        // tickClientLoad()
        let load = match load {
            LoadState::WaitingForPlayerChunk {
                timeout_after,
                section_ready,
                ..
            } => {
                if now > timeout_after {
                    warn!("timed out waiting for the player's chunk, loading anyway");
                    LoadState::Ready { ready_at: now }
                } else if section_ready {
                    LoadState::Ready { ready_at: now }
                } else {
                    load
                }
            }
            other => other,
        };
        self.load = Some(load);
        // isLevelReady(): close delay is 0 for a normal join.
        if let LoadState::Ready { ready_at } = load
            && now >= ready_at
        {
            self.load = None;
            if !self.client_loaded {
                net.send(&sb::PlayerLoaded);
                self.client_loaded = true;
                info!("player loaded");
                return true;
            }
        }
        false
    }

    /// `AbstractSignEditScreen.isValid` and `SignBlockEntity.playerIsTooFarAwayToEdit`.
    fn can_edit_sign(&self, (x, y, z): (i32, i32, i32)) -> bool {
        let is_sign = self
            .world
            .block_state(x, y, z)
            .is_some_and(|state| Registry::get().block_of(state).name.ends_with("_sign"));
        let player = &self.player.physics;
        let eye = player.eye_position();
        let (x, y, z) = (f64::from(x), f64::from(y), f64::from(z));
        let dx = eye.x - eye.x.clamp(x, x + 1.0);
        let dy = eye.y - eye.y.clamp(y, y + 1.0);
        let dz = eye.z - eye.z.clamp(z, z + 1.0);
        let range = player.attributes.value(BLOCK_INTERACTION_RANGE) + 4.0;
        is_sign && dx * dx + dy * dy + dz * dz < range * range
    }

    /// Render-thread work that happens once per frame.
    pub fn on_frame(&mut self) {
        let Some(LoadState::WaitingForPlayerChunk {
            timeout_after,
            ready_in_frames,
            section_ready: false,
        }) = self.load
        else {
            return;
        };
        let ready_in_frames = match ready_in_frames {
            Some(0) => {
                self.load = Some(LoadState::WaitingForPlayerChunk {
                    timeout_after,
                    ready_in_frames: None,
                    section_ready: true,
                });
                return;
            }
            Some(n) => Some(n - 1),
            // The section can compile once the camera's chunk and all eight
            // neighbours are present.
            None if self.camera_neighbourhood_loaded() => Some(rand::thread_rng().gen_range(1..=3)),
            None => None,
        };
        self.load = Some(LoadState::WaitingForPlayerChunk {
            timeout_after,
            ready_in_frames,
            section_ready: false,
        });
    }

    fn camera_neighbourhood_loaded(&self) -> bool {
        let cx = crate::math::floor(self.player.physics.pos.x) >> 4;
        let cz = crate::math::floor(self.player.physics.pos.z) >> 4;
        (-1..=1).all(|dx| (-1..=1).all(|dz| self.world.has_chunk(cx + dx, cz + dz)))
    }
}

/// `ClientboundPlayerLookAtPacket.getPosition`: an entity target wins over
/// the packet coordinates, but only while that entity is still tracked.
fn look_target(entities: &crate::entities::Entities, look: &cb::PlayerLookAt) -> Vec3 {
    look.entity
        .and_then(|(id, anchor)| {
            entities
                .get(id)
                .map(|entity| entity.anchor_position(anchor))
        })
        .unwrap_or_else(|| Vec3::new(look.x, look.y, look.z))
}

impl Game {
    pub(super) fn handle_play(&mut self, packet: RawPacket) -> Result<(), ClientError> {
        match packet.id {
            cb::Login::ID => {
                let login = packet.decode::<cb::Login>()?;
                info!(
                    entity_id = login.player_id,
                    dimension = %login.spawn.dimension,
                    game_type = ?login.spawn.game_type,
                    "joined level"
                );
                let play = PlayState::new(&login, self.config.account.chat_keys(), &self.session);
                self.key_intent = Default::default();
                self.link.emit(crate::BotEvent::Spawned {
                    entity_id: login.player_id,
                    dimension: login.spawn.dimension.to_string(),
                });
                self.aim = None;
                debug!(
                    min_y = play.world.height.min_y,
                    height = play.world.height.height,
                    "dimension"
                );
                self.play = Some(play);
            }
            cb::Ping::ID => {
                let id = packet.decode::<cb::Ping>()?.id;
                self.net.send(&sb::Pong { id });
            }
            cb::PlayerPosition::ID => {
                let pos = packet.decode::<cb::PlayerPosition>()?;
                let play = play_mut(&mut self.play)?;
                play.player.apply_teleport(&pos.change, pos.relatives);
                play.game_mode.on_teleport(&self.net);
                let p = &play.player.physics;
                debug!(
                    x = p.pos.x,
                    y = p.pos.y,
                    z = p.pos.z,
                    id = pos.id,
                    relatives = pos.relatives,
                    vy = p.delta_movement.y,
                    on_ground = p.on_ground,
                    "teleported"
                );
                self.net.send(&sb::AcceptTeleportation {
                    id: pos.id,
                    x: p.pos.x,
                    y: p.pos.y,
                    z: p.pos.z,
                    y_rot: p.y_rot,
                    x_rot: p.x_rot,
                });
            }
            cb::PlayerRotation::ID => {
                let rot = packet.decode::<cb::PlayerRotation>()?;
                let play = play_mut(&mut self.play)?;
                let p = &mut play.player.physics;
                p.y_rot = if rot.relative_y {
                    p.y_rot + rot.y_rot
                } else {
                    rot.y_rot
                };
                p.x_rot = crate::math::clamp_f32(
                    if rot.relative_x {
                        p.x_rot + rot.x_rot
                    } else {
                        rot.x_rot
                    },
                    -90.0,
                    90.0,
                );
                self.net.send(&sb::MovePlayerRot {
                    y_rot: p.y_rot,
                    x_rot: p.x_rot,
                    flags: 0,
                });
            }
            cb::GameEvent::ID => {
                let event = packet.decode::<cb::GameEvent>()?;
                let play = play_mut(&mut self.play)?;
                match event.event {
                    cb::GameEvent::LEVEL_CHUNKS_LOAD_START => {
                        if let Some(LoadState::WaitingForServer { timeout_after }) = play.load {
                            play.load = Some(LoadState::WaitingForPlayerChunk {
                                timeout_after,
                                ready_in_frames: None,
                                section_ready: false,
                            });
                        }
                    }
                    cb::GameEvent::CHANGE_GAME_MODE => {
                        let mut id: &[u8] = &[event.param as u8];
                        play.game_type = GameType::decode(&mut id)?;
                        play.player.physics.spectator = play.game_type == GameType::Spectator;
                        play.inventory.creative = play.game_type == GameType::Creative;
                    }
                    cb::GameEvent::WIN_GAME => {
                        self.link.emit(crate::BotEvent::WinGame);
                    }
                    cb::GameEvent::RAIN_LEVEL_CHANGE => {
                        // `ClientPacketListener.handleGameEvent`: the level's
                        // rain level, which `isRainingAt` compares to 0.2.
                        play.world.rain_level = event.param;
                    }
                    _ => {}
                }
            }
            cb::LevelChunkWithLight::ID => {
                let packet = packet.decode::<cb::LevelChunkWithLight>()?;
                let play = play_mut(&mut self.play)?;
                let chunk = Chunk::read_packet(
                    &packet.data.0,
                    Registry::get().state_count(),
                    play.biome_count,
                )?;
                play.world.insert_chunk(packet.x, packet.z, chunk);
            }
            cb::OpenSignEditor::ID => {
                let packet = packet.decode::<cb::OpenSignEditor>()?;
                let play = play_mut(&mut self.play)?;
                play.sign_editor = Some(SignEditor {
                    pos: rapidbot_world::unpack_block_pos(packet.pos),
                    slot: packet.slot,
                });
                play.player.physics.held_keys = Default::default();
            }
            cb::BlockEntityData::ID => {
                let data = packet.decode::<cb::BlockEntityData>()?;
                let (x, y, z) = rapidbot_world::unpack_block_pos(data.pos);
                let play = play_mut(&mut self.play)?;
                if !play
                    .world
                    .apply_block_entity_data(x, y, z, data.type_id, data.tag)
                {
                    debug!(
                        x,
                        y,
                        z,
                        type_id = data.type_id,
                        "ignored block entity data for an unloaded or different entity"
                    );
                }
            }
            cb::ForgetLevelChunk::ID => {
                let forget = packet.decode::<cb::ForgetLevelChunk>()?;
                play_mut(&mut self.play)?
                    .world
                    .remove_chunk(forget.x(), forget.z());
            }
            cb::BlockUpdate::ID => {
                let update = packet.decode::<cb::BlockUpdate>()?;
                let (x, y, z) = rapidbot_world::unpack_block_pos(update.pos);
                let play = play_mut(&mut self.play)?;
                // setServerVerifiedBlockState: a predicted block waits for its ack.
                let ours = play.game_mode.server_block((x, y, z), update.state as u32);
                if !ours {
                    play.world.set_block_state(x, y, z, update.state as u32);
                }
            }
            cb::BlockChangedAck::ID => {
                let sequence = packet.decode::<cb::BlockChangedAck>()?.sequence;
                let play = play_mut(&mut self.play)?;
                play.game_mode.block_changed_ack(
                    sequence,
                    &mut play.world,
                    &mut play.player.physics,
                );
            }
            cb::SectionBlocksUpdate::ID => {
                let update = packet.decode::<cb::SectionBlocksUpdate>()?;
                let (sx, sy, sz) = rapidbot_world::unpack_section_pos(update.section);
                let play = play_mut(&mut self.play)?;
                for change in update.updates {
                    let v = change.0;
                    let state = (v >> 12) as u32;
                    let rel = (v & 0xfff) as i32;
                    let (x, z, y) = (rel >> 8 & 15, rel >> 4 & 15, rel & 15);
                    let pos = (sx * 16 + x, sy * 16 + y, sz * 16 + z);
                    if play.game_mode.server_block(pos, state) {
                        // Our own predicted change coming back.
                        continue;
                    }
                    play.world.set_block_state(pos.0, pos.1, pos.2, state);
                }
            }
            cb::UpdateAttributes::ID => {
                let update = packet.decode::<cb::UpdateAttributes>()?;
                let play = play_mut(&mut self.play)?;
                if update.entity_id != play.player.id {
                    // Of other entities only the size matters to us.
                    for snapshot in update.attributes {
                        let Some(info) = Registry::get().attribute(snapshot.attribute as u32)
                        else {
                            continue;
                        };
                        if info.name != "minecraft:scale" {
                            continue;
                        }
                        let mut instance = rapidbot_physics::attributes::Instance::new(
                            snapshot.base,
                            info.min,
                            info.max,
                        );
                        for m in &snapshot.modifiers {
                            if let Some(op) = Operation::from_id(m.operation) {
                                instance.add_modifier(&m.id.normalized(), m.amount, op);
                            }
                        }
                        play.entities.set_scale(update.entity_id, instance.value());
                    }
                } else {
                    for snapshot in update.attributes {
                        let Some(info) = Registry::get().attribute(snapshot.attribute as u32)
                        else {
                            continue;
                        };
                        let modifiers: Vec<(String, f64, Operation)> = snapshot
                            .modifiers
                            .into_iter()
                            .filter_map(|m| {
                                Some((
                                    m.id.normalized().into_owned(),
                                    m.amount,
                                    Operation::from_id(m.operation)?,
                                ))
                            })
                            .collect();
                        play.player.physics.apply_attribute_snapshot(
                            &info.name,
                            snapshot.base,
                            &modifiers,
                        );
                    }
                }
            }
            cb::PlayerAbilities::ID => {
                let a = packet.decode::<cb::PlayerAbilities>()?;
                let play = play_mut(&mut self.play)?;
                let abilities = &mut play.player.physics.abilities;
                abilities.invulnerable = a.flags & 1 != 0;
                abilities.flying = a.flags & 2 != 0;
                abilities.may_fly = a.flags & 4 != 0;
                abilities.instabuild = a.flags & 8 != 0;
                abilities.flying_speed = a.flying_speed;
                abilities.walking_speed = a.walking_speed;
            }
            cb::InitializeBorder::ID => {
                let border = packet.decode::<cb::InitializeBorder>()?;
                let play = play_mut(&mut self.play)?;
                let world_border = &mut play.player.physics.world_border;
                world_border.set_center(border.center_x, border.center_z);
                let ticks = u32::try_from(border.lerp_time.0.max(0)).unwrap_or(u32::MAX);
                if ticks > 0 {
                    world_border.lerp_size_between(border.old_size, border.new_size, ticks);
                } else {
                    world_border.set_size(border.new_size);
                }
                world_border.set_absolute_max_size(border.absolute_max_size);
                world_border.set_warning_blocks(border.warning_blocks);
                world_border.set_warning_time(border.warning_time);
            }
            cb::SetBorderCenter::ID => {
                let border = packet.decode::<cb::SetBorderCenter>()?;
                play_mut(&mut self.play)?
                    .player
                    .physics
                    .world_border
                    .set_center(border.center_x, border.center_z);
            }
            cb::SetBorderLerpSize::ID => {
                let border = packet.decode::<cb::SetBorderLerpSize>()?;
                let ticks = u32::try_from(border.lerp_time.0.max(0)).unwrap_or(u32::MAX);
                let world_border = &mut play_mut(&mut self.play)?.player.physics.world_border;
                if ticks == 0 {
                    world_border.set_size(border.new_size);
                } else {
                    world_border.lerp_size_between(border.old_size, border.new_size, ticks);
                }
            }
            cb::SetBorderSize::ID => {
                let border = packet.decode::<cb::SetBorderSize>()?;
                play_mut(&mut self.play)?
                    .player
                    .physics
                    .world_border
                    .set_size(border.size);
            }
            cb::SetBorderWarningDelay::ID => {
                let border = packet.decode::<cb::SetBorderWarningDelay>()?;
                play_mut(&mut self.play)?
                    .player
                    .physics
                    .world_border
                    .set_warning_time(border.warning_delay);
            }
            cb::SetBorderWarningDistance::ID => {
                let border = packet.decode::<cb::SetBorderWarningDistance>()?;
                play_mut(&mut self.play)?
                    .player
                    .physics
                    .world_border
                    .set_warning_blocks(border.warning_blocks);
            }
            cb::Cooldown::ID => {
                // `handleItemCooldown`: a zero duration clears the group.
                let cooldown = packet.decode::<cb::Cooldown>()?;
                let play = play_mut(&mut self.play)?;
                if cooldown.duration == 0 {
                    play.player
                        .physics
                        .cooldowns
                        .remove(&cooldown.cooldown_group.0);
                } else {
                    play.player
                        .physics
                        .cooldowns
                        .add(cooldown.cooldown_group.0, cooldown.duration);
                }
            }
            cb::SetHealth::ID => {
                let health = packet.decode::<cb::SetHealth>()?;
                let play = play_mut(&mut self.play)?;
                play.player.physics.food_level = health.food;
                play.player.physics.health = Some(health.health);
                let dead = health.health <= 0.0;
                if dead && !play.player.physics.dead {
                    info!("died");
                    play.sign_editor = None;
                    play.death_time = 0;
                    if self.config.auto_respawn {
                        // The button unlocks after 20 ticks; then a person
                        // takes a moment to click it.
                        let delay = rapidbot_human::reaction_time(&mut self.noise, 1.4, 0.5, 0.0);
                        play.respawn_in = Some(20 + (delay * 20.0) as u32);
                    }
                    self.key_intent = Default::default();
                    self.aim = None;
                    self.link.emit(crate::BotEvent::Died);
                }
                play.player.physics.dead = dead;
            }
            cb::SetEntityMotion::ID => {
                let motion = packet.decode::<cb::SetEntityMotion>()?;
                let play = play_mut(&mut self.play)?;
                if motion.entity_id == play.player.id {
                    // Entity.lerpMotion: the velocity replaces ours.
                    let v = Vec3::new(motion.movement.x, motion.movement.y, motion.movement.z);
                    debug!(x = v.x, y = v.y, z = v.z, "velocity set");
                    play.player.physics.delta_movement = v;
                }
            }
            cb::SetPassengers::ID => {
                let passengers = packet.decode::<cb::SetPassengers>()?;
                let ids: Vec<i32> = passengers.passengers.iter().map(|id| id.0).collect();
                let play = play_mut(&mut self.play)?;
                if let Some(vehicle) = play.entities.get(passengers.vehicle) {
                    if ids.contains(&play.player.id) {
                        let authoritative = vehicle.is_local_authoritative_vehicle()
                            && ids.first() == Some(&play.player.id);
                        play.player.set_passengers(vehicle, &ids, authoritative);
                    } else if play.player.riding_vehicle() == Some(passengers.vehicle) {
                        play.player.dismount();
                    }
                } else {
                    warn!(
                        vehicle = passengers.vehicle,
                        "passengers for unknown entity"
                    );
                }
            }
            cb::MoveVehicle::ID => {
                let motion = packet.decode::<cb::MoveVehicle>()?;
                let play = play_mut(&mut self.play)?;
                if play.player.riding_vehicle().is_some()
                    && play
                        .player
                        .snap_vehicle(&mut play.entities, motion.moving_to)
                {
                    // `Entity.recordMovement` →
                    // `InterpolationHandler.applyPredictedMovement`: vanilla
                    // advances its interpolation baseline by the client's own
                    // moves and lets the server's packet re-target it. A
                    // headless client has no render interpolation, so a
                    // correction lands directly: the simulated boat takes the
                    // server's position and yaw and goes on from there.
                    let pos = Vec3::new(
                        motion.moving_to.position.x,
                        motion.moving_to.position.y,
                        motion.moving_to.position.z,
                    );
                    if let Some(boat) = &mut play.boat {
                        boat.set_corrected(pos, motion.moving_to.y_rot);
                    }
                    if let Some(echo) = play.player.serverbound_vehicle() {
                        self.net.send(&echo);
                    }
                }
            }
            cb::Explode::ID => {
                let explode = packet.decode::<cb::Explode>()?;
                let play = play_mut(&mut self.play)?;
                if let Some(k) = explode.player_knockback {
                    let v = Vec3::new(k.x, k.y, k.z);
                    play.player.physics.delta_movement = play.player.physics.delta_movement.plus(v);
                }
            }
            cb::PlayerLookAt::ID => {
                let look = packet.decode::<cb::PlayerLookAt>()?;
                let play = play_mut(&mut self.play)?;
                let target = look_target(&play.entities, &look);
                play.player.physics.look_at(look.from_anchor == 1, target);
            }
            cb::SetHeldSlot::ID => {
                packet.decode::<cb::SetHeldSlot>()?;
                play_mut(&mut self.play)?
                    .inventory
                    .set_held_slot(&packet.body)?;
                self.slot_press = None;
            }
            cb::TickingState::ID => {
                let state = packet.decode::<cb::TickingState>()?;
                let tick_rate = &mut play_mut(&mut self.play)?.tick_rate;
                tick_rate.set_tick_rate(state.tick_rate);
                tick_rate.set_frozen(state.frozen);
            }
            cb::TickingStep::ID => {
                let step = packet.decode::<cb::TickingStep>()?;
                play_mut(&mut self.play)?
                    .tick_rate
                    .set_frozen_ticks_to_run(step.tick_steps);
            }
            cb::OpenScreen::ID => {
                let play = play_mut(&mut self.play)?;
                play.inventory.open_screen(&packet.body)?;
                play.sign_editor = None;
            }
            ids::CONTAINER_CLOSE => {
                play_mut(&mut self.play)?.inventory.close_container();
                self.close_press = None;
            }
            ids::CONTAINER_SET_CONTENT => {
                if let Err(e) = play_mut(&mut self.play)?
                    .inventory
                    .set_content(&packet.body)
                {
                    warn!("could not read container contents: {e}");
                }
            }
            ids::CONTAINER_SET_DATA => {
                play_mut(&mut self.play)?.inventory.set_data(&packet.body)?;
            }
            ids::SET_PLAYER_INVENTORY => {
                if let Err(e) = play_mut(&mut self.play)?
                    .inventory
                    .set_player_inventory(&packet.body)
                {
                    warn!("could not read an inventory slot: {e}");
                }
            }
            ids::SET_CURSOR_ITEM => {
                if let Err(e) = play_mut(&mut self.play)?.inventory.set_cursor(&packet.body) {
                    warn!("could not read the cursor item: {e}");
                }
            }
            cb::SystemChat::ID => {
                let chat = packet.decode::<cb::SystemChat>()?;
                let text = match &self.packs {
                    Some(packs) => {
                        crate::text::nbt_to_plain_translated(&chat.content, packs.translations())
                    }
                    None => crate::text::nbt_to_plain(&chat.content),
                };
                debug!(overlay = chat.overlay, "system chat: {text}");
                self.link.emit(crate::BotEvent::SystemMessage {
                    text,
                    overlay: chat.overlay,
                });
            }
            ids::ADD_ENTITY => {
                play_mut(&mut self.play)?
                    .entities
                    .add_entity(&packet.body)?;
            }
            ids::REMOVE_ENTITIES => play_mut(&mut self.play)?
                .entities
                .remove_entities(&packet.body)?,
            ids::MOVE_ENTITY_POS | ids::MOVE_ENTITY_POS_ROT => {
                play_mut(&mut self.play)?
                    .entities
                    .move_entity(&packet.body, packet.id == ids::MOVE_ENTITY_POS_ROT)?
            }
            ids::MOVE_ENTITY_ROT => play_mut(&mut self.play)?
                .entities
                .rotate_entity(&packet.body)?,
            ids::ENTITY_POSITION_SYNC => play_mut(&mut self.play)?
                .entities
                .position_sync(&packet.body)?,
            ids::TELEPORT_ENTITY => play_mut(&mut self.play)?
                .entities
                .teleport_entity(&packet.body)?,
            ids::PLAYER_INFO_UPDATE => {
                let keys = self.config.profile_keys.as_ref();
                play_mut(&mut self.play)?
                    .entities
                    .player_info_update(&packet.body, keys)?;
            }
            ids::PLAYER_INFO_REMOVE => play_mut(&mut self.play)?
                .entities
                .player_info_remove(&packet.body)?,
            ids::UPDATE_MOB_EFFECT | ids::REMOVE_MOB_EFFECT => {
                let mut body = packet.body.as_slice();
                let entity = VarInt::decode(&mut body)?.0;
                let effect = VarInt::decode(&mut body)?.0;
                let play = play_mut(&mut self.play)?;
                if entity == play.player.id
                    && let Some(name) = Registry::get().mob_effects.get(effect as usize)
                {
                    let amplifier = if packet.id == ids::UPDATE_MOB_EFFECT {
                        Some(VarInt::decode(&mut body)?.0)
                    } else {
                        None
                    };
                    play.player.physics.effects.set(name, amplifier);
                }
            }
            ids::SET_ENTITY_DATA => {
                let mut body = packet.body.as_slice();
                let entity = VarInt::decode(&mut body)?.0;
                let play = play_mut(&mut self.play)?;
                if entity == play.player.id {
                    apply_own_entity_data(&mut play.player.physics, body)?;
                } else if let Err(e) = play.entities.set_entity_data(entity, body) {
                    warn!("could not read entity data: {e}");
                }
            }
            ids::SET_EQUIPMENT => {
                play_mut(&mut self.play)?
                    .entities
                    .set_equipment(&packet.body)?;
            }
            ids::CONTAINER_SET_SLOT => {
                let mut body = packet.body.as_slice();
                let _container = VarInt::decode(&mut body)?.0;
                let _state = VarInt::decode(&mut body)?;
                let _slot = i16::decode(&mut body)?;
                let play = play_mut(&mut self.play)?;
                if let Err(e) = play.inventory.set_slot(&packet.body) {
                    warn!("could not read an item stack: {e}");
                }
            }
            ids::PLAYER_CHAT => {
                let play = play_mut(&mut self.play)?;
                let entities = &play.entities;
                // A broken chat chain disconnects, as vanilla does.
                let processed = play
                    .chat
                    .player_chat(
                        &packet.body,
                        |sender| entities.player_info(sender),
                        play.enforces_secure_chat,
                    )
                    .map_err(|e| ClientError::Protocol(e.to_string()))?;
                if let Some(offset) = processed.ack {
                    self.net.send(&sb::ChatAck { offset });
                }
                if let Some(message) = processed.incoming {
                    let from = entities
                        .player_info(&message.sender)
                        .map(|i| i.name.clone());
                    debug!(?from, "chat: {}", message.text);
                    self.link.emit(crate::BotEvent::Chat {
                        sender: message.sender,
                        name: from,
                        text: message.text,
                    });
                }
            }
            ids::DELETE_CHAT => {
                play_mut(&mut self.play)?
                    .chat
                    .delete_chat(&packet.body)
                    .map_err(|e| ClientError::Protocol(e.to_string()))?;
            }
            ids::COMMANDS => match crate::commands::CommandTree::decode(&packet.body) {
                Ok(tree) => play_mut(&mut self.play)?.commands = tree,
                Err(e) => warn!("could not read the command tree: {e}"),
            },
            ids::DISGUISED_CHAT | ids::SET_TITLE_TEXT => {
                let mut body = packet.body.as_slice();
                let content = rapidbot_nbt::Tag::decode(&mut body)?;
                let text = match &self.packs {
                    Some(packs) => {
                        crate::text::nbt_to_plain_translated(&content, packs.translations())
                    }
                    None => crate::text::nbt_to_plain(&content),
                };
                debug!("message: {text}");
            }
            cb::UpdateTags::ID => {
                let payload = packet.decode::<cb::UpdateTags>()?.data.0;
                play_mut(&mut self.play)?.tags.apply(&payload)?;
            }
            cb::Respawn::ID => {
                let respawn = packet.decode::<cb::Respawn>()?;
                let height = dimension_height(&self.session, respawn.spawn.dimension_type);
                let dimension = respawn.spawn.dimension.to_string();
                let play = play_mut(&mut self.play)?;
                // handleRespawn closes an open container on the old player
                // before replacing them.
                if let Some(container) = &play.inventory.container {
                    self.net.send(&sb::ContainerClose {
                        container_id: container.id,
                    });
                }
                let changed = play.apply_respawn(&respawn.spawn, respawn.data_to_keep, height);
                info!(%dimension, keep = respawn.data_to_keep, changed, "respawn");
                play.player.physics.fast_lava =
                    fast_lava(&self.session, respawn.spawn.dimension_type);
                play.world.biomes = biome_weather(&self.session);
                play.world.can_have_weather =
                    can_have_weather(&self.session, respawn.spawn.dimension_type, &dimension);
                play.world.sea_level = respawn.spawn.sea_level;
                self.slot_press = None;
                self.close_press = None;
                self.aim = None;
                self.key_intent = Default::default();
                self.link.emit(crate::BotEvent::Spawned {
                    entity_id: play.player.id,
                    dimension,
                });
            }
            cb::CustomPayload::ID => {
                let payload = packet.decode::<cb::CustomPayload>()?;
                let brand = String::decode(&mut payload.data.0.as_slice())?;
                self.session.server_brand = Some(brand);
            }
            cb::CookieRequest::ID => {
                let key = packet.decode::<cb::CookieRequest>()?.key;
                let payload = self.session.cookies.get(&key).cloned().map(ByteArray);
                self.net.send(&sb::CookieResponse { key, payload });
            }
            cb::StoreCookie::ID => {
                let cookie = packet.decode::<cb::StoreCookie>()?;
                self.session.cookies.insert(cookie.key, cookie.payload.0);
            }
            cb::ResourcePackPush::ID => {
                let push = packet.decode::<cb::ResourcePackPush>()?;
                self.resource_pack_push(push.id, &push.url, &push.hash.0, push.required)?;
            }
            ids::RESOURCE_PACK_POP => {
                let id = Option::<uuid::Uuid>::decode(&mut packet.body.as_slice())?;
                if let Some(packs) = &mut self.packs {
                    packs.pop(id);
                }
            }
            cb::Transfer::ID => {
                let t = packet.decode::<cb::Transfer>()?;
                return Err(ClientError::Transfer {
                    host: t.host,
                    port: t.port,
                });
            }
            cb::StartConfiguration::ID => {
                // handleConfigurationStart: drop the level, switch to
                // configuration and acknowledge.
                info!("server started reconfiguration");
                self.play = None;
                self.net.send(&sb::ConfigurationAcknowledged);
            }
            other => {
                if State::Play
                    .packet_name(rapidbot_protocol::Direction::Clientbound, other)
                    .is_none()
                {
                    warn!(id = other, "unknown play packet");
                }
            }
        }
        Ok(())
    }
}

/// `SynchedEntityData.assignValues` for the parts of our own player that
/// movement depends on: the shared flags (ID 0), the pose (ID 6) and the
/// living flags (ID 8, after `DATA_TICKS_FROZEN`). Values come in ascending
/// ID order; everything before the living flags is a simple type.
fn apply_own_entity_data(
    player: &mut rapidbot_physics::Player,
    body: &[u8],
) -> Result<(), ClientError> {
    use crate::entities::DataValue;
    use rapidbot_physics::Pose;
    for (index, value) in crate::entities::decode_entity_data(body)? {
        match (index, value) {
            (0, DataValue::Byte(flags)) => {
                let was_gliding = player.fall_flying;
                player.apply_shared_flags(flags);
                if was_gliding != player.fall_flying {
                    debug!(gliding = !was_gliding, "server changed fall flying");
                }
            }
            (6, DataValue::Pose(pose)) => {
                let pose = match pose {
                    0 => Some(Pose::Standing),
                    1 => Some(Pose::FallFlying),
                    3 => Some(Pose::Swimming),
                    4 => Some(Pose::SpinAttack),
                    5 => Some(Pose::Crouching),
                    _ => None,
                };
                if let Some(pose) = pose {
                    player.apply_synced_pose(pose);
                }
            }
            (8, DataValue::Byte(flags)) => player.apply_living_flags(flags),
            _ => {}
        }
    }
    Ok(())
}

fn play_mut(play: &mut Option<PlayState>) -> Result<&mut PlayState, ClientError> {
    play.as_mut()
        .ok_or_else(|| ClientError::Protocol("play packet before login".into()))
}

fn registry_len(session: &SessionData, name: &str) -> usize {
    session
        .registries
        .iter()
        .filter(|(registry, _)| registry.normalized() == name)
        .map(|(_, entries)| entries.len())
        .sum()
}

/// The synced ID of a named entry in a registry, which is what an item's
/// component refers to (an enchantment component holds enchantment IDs).
fn registry_entry_id(session: &SessionData, registry: &str, entry: &str) -> Option<u32> {
    let entries = session
        .registries
        .iter()
        .find(|(id, _)| id.normalized() == registry)
        .map(|(_, entries)| entries)?;
    entries
        .iter()
        .position(|candidate| candidate.id.normalized() == entry)
        .map(|index| index as u32)
}

/// Width and height of each synced `minecraft:painting_variant`, in registry
/// ID order. With a known pack accepted the server omits the entry data, so
/// fall back to the dimensions shipped in vanilla's datapack.
fn painting_variant_sizes(session: &SessionData) -> Vec<(i32, i32)> {
    session
        .registries
        .iter()
        .filter(|(registry, _)| registry.normalized() == "minecraft:painting_variant")
        .flat_map(|(_, entries)| entries.iter())
        .map(|entry| {
            let synced = entry
                .data
                .as_ref()
                .and_then(rapidbot_nbt::Tag::as_compound)
                .and_then(|data| {
                    Some((
                        data.get("width").and_then(rapidbot_nbt::Tag::as_i64)? as i32,
                        data.get("height").and_then(rapidbot_nbt::Tag::as_i64)? as i32,
                    ))
                });
            let (width, height) =
                synced.unwrap_or_else(|| vanilla_painting_size(&entry.id.normalized()));
            (width.clamp(1, 16), height.clamp(1, 16))
        })
        .collect()
}

/// `PaintingVariant` sizes from `data/minecraft/painting_variant/*.json`.
fn vanilla_painting_size(name: &str) -> (i32, i32) {
    match name {
        "minecraft:alban" => (1, 1),
        "minecraft:aztec" => (1, 1),
        "minecraft:aztec2" => (1, 1),
        "minecraft:backyard" => (3, 4),
        "minecraft:baroque" => (2, 2),
        "minecraft:bomb" => (1, 1),
        "minecraft:bouquet" => (3, 3),
        "minecraft:burning_skull" => (4, 4),
        "minecraft:bust" => (2, 2),
        "minecraft:cavebird" => (3, 3),
        "minecraft:changing" => (4, 2),
        "minecraft:cotan" => (3, 3),
        "minecraft:courbet" => (2, 1),
        "minecraft:creebet" => (2, 1),
        "minecraft:dennis" => (3, 3),
        "minecraft:donkey_kong" => (4, 3),
        "minecraft:earth" => (2, 2),
        "minecraft:endboss" => (3, 3),
        "minecraft:fern" => (3, 3),
        "minecraft:fighters" => (4, 2),
        "minecraft:finding" => (4, 2),
        "minecraft:fire" => (2, 2),
        "minecraft:graham" => (1, 2),
        "minecraft:humble" => (2, 2),
        "minecraft:kebab" => (1, 1),
        "minecraft:lowmist" => (4, 2),
        "minecraft:match" => (2, 2),
        "minecraft:meditative" => (1, 1),
        "minecraft:orb" => (4, 4),
        "minecraft:owlemons" => (3, 3),
        "minecraft:passage" => (4, 2),
        "minecraft:pigscene" => (4, 4),
        "minecraft:plant" => (1, 1),
        "minecraft:pointer" => (4, 4),
        "minecraft:pond" => (3, 4),
        "minecraft:pool" => (2, 1),
        "minecraft:prairie_ride" => (1, 2),
        "minecraft:sea" => (2, 1),
        "minecraft:skeleton" => (4, 3),
        "minecraft:skull_and_roses" => (2, 2),
        "minecraft:stage" => (2, 2),
        "minecraft:sunflowers" => (3, 3),
        "minecraft:sunset" => (2, 1),
        "minecraft:tides" => (3, 3),
        "minecraft:unpacked" => (4, 4),
        "minecraft:void" => (2, 2),
        "minecraft:wanderer" => (1, 2),
        "minecraft:wasteland" => (1, 1),
        "minecraft:water" => (2, 2),
        "minecraft:wind" => (2, 2),
        "minecraft:wither" => (2, 2),
        _ => (1, 1),
    }
}

/// `EnvironmentAttributes.FAST_LAVA` of a dimension type: from the synced
/// attributes when the server sent the entry, else true for the Nether.
fn fast_lava(session: &SessionData, id: i32) -> bool {
    let entry = session
        .registries
        .iter()
        .filter(|(registry, _)| registry.normalized() == "minecraft:dimension_type")
        .flat_map(|(_, entries)| entries.iter())
        .nth(id as usize);
    let Some(entry) = entry else { return false };
    if let Some(rapidbot_nbt::Tag::Compound(c)) = &entry.data {
        return match c.get("attributes") {
            Some(rapidbot_nbt::Tag::Compound(attributes)) => attributes
                .get("minecraft:gameplay/fast_lava")
                .and_then(rapidbot_nbt::Tag::as_i64)
                .is_some_and(|v| v != 0),
            _ => false,
        };
    }
    entry.id.normalized() == "minecraft:the_nether"
}

/// `Level.canHaveWeather`: the dimension type has skylight, no ceiling, and
/// the dimension is not the End. From the synced dimension type when the
/// server sent the entry, else "any dimension but the Nether and the End".
fn can_have_weather(session: &SessionData, id: i32, dimension: &str) -> bool {
    if dimension == "minecraft:the_end" {
        return false;
    }
    let entry = session
        .registries
        .iter()
        .filter(|(registry, _)| registry.normalized() == "minecraft:dimension_type")
        .flat_map(|(_, entries)| entries.iter())
        .nth(id as usize);
    let Some(entry) = entry else {
        return dimension != "minecraft:the_nether";
    };
    let Some(rapidbot_nbt::Tag::Compound(c)) = &entry.data else {
        return false;
    };
    let has_skylight = c
        .get("has_skylight")
        .and_then(rapidbot_nbt::Tag::as_i64)
        .is_some_and(|v| v != 0);
    let has_ceiling = c
        .get("has_ceiling")
        .and_then(rapidbot_nbt::Tag::as_i64)
        .is_some_and(|v| v != 0);
    has_skylight && !has_ceiling
}

/// The biome registry's precipitation fields, by biome id: what
/// `World::is_raining_at` reads out of `Biome.climateSettings`. The registry
/// order is the biome id order, which is what chunk biome containers index.
fn biome_weather(session: &SessionData) -> Vec<BiomeWeather> {
    session
        .registries
        .iter()
        .filter(|(registry, _)| registry.normalized() == "minecraft:worldgen/biome")
        .flat_map(|(_, entries)| entries.iter())
        .map(|entry| {
            let Some(rapidbot_nbt::Tag::Compound(c)) = &entry.data else {
                return BiomeWeather::default();
            };
            BiomeWeather {
                has_precipitation: c
                    .get("has_precipitation")
                    .and_then(rapidbot_nbt::Tag::as_i64)
                    .is_some_and(|v| v != 0),
                temperature: c
                    .get("temperature")
                    .and_then(|tag| match tag {
                        rapidbot_nbt::Tag::Float(v) => Some(*v),
                        rapidbot_nbt::Tag::Double(v) => Some(*v as f32),
                        _ => None,
                    })
                    .unwrap_or(0.5),
                frozen: c
                    .get("temperature_modifier")
                    .and_then(rapidbot_nbt::Tag::as_str)
                    .is_some_and(|v| v == "frozen"),
            }
        })
        .collect()
}

/// Height range of the dimension type with registry ID `id`: from the
/// synced NBT when the server sent it, else vanilla's values for the name.
fn dimension_height(session: &SessionData, id: i32) -> DimensionHeight {
    let entry = session
        .registries
        .iter()
        .filter(|(registry, _)| registry.normalized() == "minecraft:dimension_type")
        .flat_map(|(_, entries)| entries.iter())
        .nth(id as usize);
    let Some(entry) = entry else {
        warn!(id, "unknown dimension type, assuming overworld height");
        return DimensionHeight::OVERWORLD;
    };
    if let Some(rapidbot_nbt::Tag::Compound(c)) = &entry.data {
        let get = |k: &str| {
            c.get(k)
                .and_then(rapidbot_nbt::Tag::as_i64)
                .map(|v| v as i32)
        };
        if let (Some(min_y), Some(height)) = (get("min_y"), get("height")) {
            return DimensionHeight { min_y, height };
        }
    }
    DimensionHeight::vanilla(&entry.id.normalized()).unwrap_or_else(|| {
        warn!(dimension = %entry.id, "unknown dimension type, assuming overworld height");
        DimensionHeight::OVERWORLD
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rapidbot_buf::{Encode, Identifier};

    fn spawn_info(dimension: &str, dimension_type: i32) -> CommonPlayerSpawnInfo {
        CommonPlayerSpawnInfo {
            dimension_type,
            dimension: Identifier::from(dimension),
            seed: 0,
            game_type: GameType::Survival,
            previous_game_type: rapidbot_protocol::packets::play::OptionalGameType(None),
            is_debug: false,
            is_flat: false,
            last_death_location: None,
            portal_cooldown: 0,
            sea_level: 63,
        }
    }

    #[test]
    fn painting_sizes_use_synced_data_or_vanilla_dimensions() {
        let mut custom = rapidbot_nbt::Compound::default();
        custom.insert("width", rapidbot_nbt::Tag::Int(4));
        custom.insert("height", rapidbot_nbt::Tag::Int(2));
        let entries = vec![
            rapidbot_protocol::packets::configuration::RegistryEntry {
                id: Identifier::from("minecraft:custom"),
                data: Some(rapidbot_nbt::Tag::Compound(custom)),
            },
            // Known-pack entries have no data; use the vanilla table.
            rapidbot_protocol::packets::configuration::RegistryEntry {
                id: Identifier::from("minecraft:backyard"),
                data: None,
            },
            rapidbot_protocol::packets::configuration::RegistryEntry {
                id: Identifier::from("minecraft:out_of_range"),
                data: Some(rapidbot_nbt::Tag::Compound(rapidbot_nbt::Compound(vec![
                    ("width".into(), rapidbot_nbt::Tag::Int(99)),
                    ("height".into(), rapidbot_nbt::Tag::Int(0)),
                ]))),
            },
        ];
        let mut session = SessionData::default();
        session
            .registries
            .push((Identifier::from("minecraft:painting_variant"), entries));
        assert_eq!(painting_variant_sizes(&session), [(4, 2), (3, 4), (16, 1)]);
    }

    fn play_state() -> PlayState {
        let login = cb::Login {
            player_id: 7,
            hardcore: false,
            levels: Vec::new(),
            max_players: 20,
            chunk_radius: 10,
            simulation_distance: 10,
            reduced_debug_info: false,
            show_death_screen: true,
            do_limited_crafting: false,
            spawn: spawn_info("minecraft:overworld", 0),
            online_mode: false,
            enforces_secure_chat: false,
        };
        PlayState::new(&login, None, &SessionData::default())
    }

    #[tokio::test]
    async fn sign_updates_use_the_side_the_server_opened() {
        use crate::{Controller, InputMode, SignTextSlot, TickContext};
        use rapidbot_buf::to_bytes;

        struct EditSign;
        impl Controller for EditSign {
            fn tick(&mut self, ctx: &mut TickContext<'_>) {
                if let Some(editor) = ctx.sign_editor() {
                    let wrong_pos = SignEditor {
                        pos: (1, 64, 0),
                        ..editor
                    };
                    let too_long = "🧱".repeat(193);
                    assert!(!ctx.finish_sign_editor(wrong_pos, ["a", "b", "c", "d"]));
                    assert!(!ctx.finish_sign_editor(editor, [&too_long, "", "", ""]));
                    assert!(!ctx.finish_sign_editor(editor, ["two\nlines", "", "", ""]));
                    assert!(ctx.finish_sign_editor(editor, ["a", "b", "c", "d"]));
                }
            }
        }

        let mut config = crate::ClientConfig::new(
            "localhost",
            crate::Account::Offline {
                name: "Alex".into(),
            },
        );
        config.input_mode = InputMode::Direct;
        let (net, mut sent) = PacketSender::for_test();
        let (_incoming, inbound) = std::sync::mpsc::channel();
        let (events, _received) = tokio::sync::mpsc::unbounded_channel();
        let mut game = Game::new(
            config,
            net,
            inbound,
            SessionData::default(),
            Box::new(EditSign),
            crate::bot::BotLink {
                events,
                stop: Default::default(),
                chat: Default::default(),
            },
            tokio::runtime::Handle::current(),
        );
        let mut play = play_state();
        play.client_loaded = true;
        play.player.physics.set_pos(Vec3::new(0.5, 64.0, 2.5));
        play.world.insert_chunk(0, 0, Chunk::empty(24));
        let sign = Registry::get().block_by_name("minecraft:oak_sign").unwrap();
        play.world.set_block_state(0, 64, 0, sign.default_state);
        game.play = Some(play);

        for slot in [SignTextSlot::Front, SignTextSlot::Back] {
            let open = cb::OpenSignEditor {
                pos: rapidbot_world::pack_block_pos(0, 64, 0),
                slot,
            };
            game.handle_play(RawPacket {
                id: cb::OpenSignEditor::ID,
                body: to_bytes(&open),
            })
            .unwrap();
            game.tick();
            game.tick();
            let mut updates = Vec::new();
            while let Ok(frame) = sent.try_recv() {
                let mut body = frame.as_slice();
                if VarInt::decode(&mut body).unwrap().0 == sb::SignUpdate::ID {
                    updates.push(sb::SignUpdate::from_body(body).unwrap());
                }
            }
            assert_eq!(
                updates,
                [sb::SignUpdate {
                    pos: open.pos,
                    line_one: "a".into(),
                    line_two: "b".into(),
                    line_three: "c".into(),
                    line_four: "d".into(),
                    slot,
                }]
            );
            assert_eq!(game.play.as_ref().unwrap().sign_editor, None);
        }
    }

    #[test]
    fn respawn_replaces_the_level_only_when_the_dimension_changes() {
        let mut play = play_state();
        play.client_loaded = true;
        play.world.insert_chunk(0, 0, Chunk::empty(24));
        play.entities
            .insert_for_test(crate::entities::Entity::test_entity(
                42,
                "minecraft:zombie",
                Vec3::new(1.0, 64.0, 1.0),
            ));
        play.player.physics.pos = Vec3::new(1.0, 64.0, 1.0);
        play.inventory.selected = 5;

        // Same dimension: the level and its entities stay, but a new player
        // starts with an empty inventory and waits for the chunks again.
        assert!(!play.apply_respawn(
            &spawn_info("minecraft:overworld", 0),
            0,
            DimensionHeight::OVERWORLD
        ));
        assert!(play.world.has_chunk(0, 0));
        assert!(play.entities.get(42).is_some());
        assert_eq!(play.player.physics.pos, Vec3::ZERO);
        assert_eq!(play.inventory.selected, 0);
        assert!(!play.client_loaded);
        assert!(play.load.is_some());

        // A different dimension creates a ClientLevel: no chunks, entities,
        // or old height range survive.
        assert!(play.apply_respawn(
            &spawn_info("minecraft:the_nether", 1),
            0,
            DimensionHeight::NETHER
        ));
        assert_eq!(play.dimension, "minecraft:the_nether");
        assert_eq!(play.world.height, DimensionHeight::NETHER);
        assert_eq!(play.world.chunk_count(), 0);
        assert!(play.entities.get(42).is_none());
    }

    #[test]
    fn signed_chat_still_arrives_after_dimension_change() {
        use crate::chat::{ChatState, Outgoing};
        use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};

        let mut play = play_state();
        let sender_id = Uuid::from_u128(42);
        let timestamp = 1_700_000_000_000i64;
        let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
        let private_key = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        let public_key = key.to_public_key().to_public_key_der().unwrap();
        let mut sender = ChatState::new();
        let session_id = sender.start_session(sender_id, &private_key).unwrap();

        // The server announces the sender and their chat session before travel.
        let mut player_info = Vec::new();
        (1u8 | 2).encode(&mut player_info); // add player and initialize chat
        VarInt(1).encode(&mut player_info);
        sender_id.encode(&mut player_info);
        "Alex".encode(&mut player_info);
        VarInt(0).encode(&mut player_info); // profile properties
        true.encode(&mut player_info); // chat session present
        session_id.encode(&mut player_info);
        (timestamp + 60_000).encode(&mut player_info); // key expiry
        ByteArray(public_key.as_bytes().to_vec()).encode(&mut player_info);
        ByteArray(Vec::new()).encode(&mut player_info); // no service signature in this fixture
        play.entities
            .player_info_update(&player_info, None)
            .unwrap();

        assert!(play.apply_respawn(
            &spawn_info("minecraft:the_nether", 1),
            0,
            DimensionHeight::NETHER
        ));

        // The sender can still send signed chat without another player-info update.
        let Outgoing::Chat(message) = sender.chat("Hello from the Overworld", timestamp) else {
            panic!("expected a chat message");
        };
        let mut player_chat = Vec::new();
        VarInt(0).encode(&mut player_chat); // connection chat index
        sender_id.encode(&mut player_chat);
        VarInt(0).encode(&mut player_chat); // sender's chat index
        true.encode(&mut player_chat); // signature present
        player_chat.extend_from_slice(message.signature.unwrap().as_slice());
        message.message.encode(&mut player_chat);
        message.timestamp.encode(&mut player_chat);
        message.salt.encode(&mut player_chat);
        VarInt(0).encode(&mut player_chat); // last-seen signatures
        false.encode(&mut player_chat); // unsigned content absent
        VarInt(0).encode(&mut player_chat); // pass-through filter

        let incoming = play
            .chat
            .player_chat(&player_chat, |id| play.entities.player_info(id), true)
            .unwrap()
            .incoming
            .expect("signed chat should arrive after changing dimensions");
        assert_eq!(incoming.sender, sender_id);
        assert_eq!(incoming.text, message.message);
    }

    fn chat_keys() -> ChatKeys {
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 1024).unwrap();
        let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
        ChatKeys {
            private_key_pem: pem,
            public_key_der: vec![1, 2, 3],
            signature_v2: vec![4, 5],
            expires_at: 42,
            refreshed_after: 0,
        }
    }

    /// A play state that announced a chat session on login.
    fn online_play_state(keys: &ChatKeys) -> PlayState {
        let login = cb::Login {
            player_id: 7,
            hardcore: false,
            levels: Vec::new(),
            max_players: 20,
            chunk_radius: 10,
            simulation_distance: 10,
            reduced_debug_info: false,
            show_death_screen: true,
            do_limited_crafting: false,
            spawn: spawn_info("minecraft:overworld", 0),
            online_mode: true,
            enforces_secure_chat: false,
        };
        let session = SessionData {
            profile: Some(rapidbot_protocol::packets::login::GameProfile {
                id: Uuid::from_u128(1),
                name: "Steve".into(),
                properties: Vec::new(),
            }),
            ..SessionData::default()
        };
        PlayState::new(&login, Some(keys), &session)
    }

    /// `ProfileKeyPairManager.shouldRefreshKeyPair`: an online session whose
    /// declared pair is due, at most once an hour, never while a fetch is
    /// running, and never without a session.
    #[test]
    fn a_chat_key_pair_is_renewed_once_hourly_when_due() {
        let keys = chat_keys();
        let mut play = online_play_state(&keys);
        assert!(play.pending_chat_session.is_some(), "announced on login");
        assert_eq!(play.chat_profile, Some(Uuid::from_u128(1)));
        let now = wall_millis();
        assert!(!play.chat_keys_due(now), "the hour has not passed yet");

        // Both the hourly minimum and the pair's own `refreshed_after` pass.
        play.chat_key_refresh_at = 0;
        play.chat_key_refreshed_after = 0;
        assert!(play.chat_keys_due(now));
        play.chat_key_refresh_pending = true;
        assert!(!play.chat_keys_due(now), "one fetch at a time");
        play.chat_key_refresh_pending = false;
        play.chat_profile = None;
        assert!(!play.chat_keys_due(now), "offline mode never refreshes");
    }

    /// `setKeyPair` for a finished fetch: the new pair is announced with
    /// `chat_session_update`.
    #[test]
    fn a_renewed_pair_is_announced_with_chat_session_update() {
        let keys = chat_keys();
        let mut play = online_play_state(&keys);
        play.chat_key_refresh_at = 0;
        play.chat_key_refreshed_after = 0;
        let (net, mut sent) = PacketSender::for_test();
        play.finish_chat_key_renewal(Ok(keys.clone()), &net);

        let mut ids = Vec::new();
        while let Ok(frame) = sent.try_recv() {
            let mut body = frame.as_slice();
            ids.push(VarInt::decode(&mut body).unwrap().0);
            if ids.last() == Some(&sb::ChatSessionUpdate::ID) {
                let packet = sb::ChatSessionUpdate::from_body(body).unwrap();
                assert_eq!(packet.expires_at, 42);
                assert_eq!(packet.public_key.0, vec![1, 2, 3]);
                assert_eq!(packet.key_signature.0, vec![4, 5]);
            }
        }
        assert_eq!(ids, [sb::ChatSessionUpdate::ID]);
        assert!(
            play.chat_key_refresh_at > wall_millis(),
            "the next window is an hour away"
        );
    }

    /// A fetch that fails keeps the announced pair and waits for the next
    /// hourly window instead of retrying every tick.
    #[test]
    fn a_failed_renewal_keeps_the_current_pair() {
        let keys = chat_keys();
        let mut play = online_play_state(&keys);
        let before = play.chat_key_refreshed_after;
        let (net, mut sent) = PacketSender::for_test();
        play.finish_chat_key_renewal(Err("offline".into()), &net);
        assert_eq!(play.chat_key_refreshed_after, before);
        assert!(sent.try_recv().is_err(), "nothing was announced");
    }

    /// The fetch itself runs on the tokio runtime, because the main thread
    /// blocks for the whole game loop.
    #[tokio::test]
    async fn poll_chat_keys_starts_a_fetch_off_the_main_thread() {
        let keys = chat_keys();
        let mut play = online_play_state(&keys);
        play.chat_key_refresh_at = 0;
        play.chat_key_refreshed_after = 0;
        let source = ChatKeySource::new({
            let keys = keys.clone();
            move || {
                let keys = keys.clone();
                async move { Ok(keys) }
            }
        });
        let (requests, results) = std::sync::mpsc::channel();
        let (net, _sent) = PacketSender::for_test();
        play.poll_chat_keys(
            &net,
            Some(&source),
            &results,
            &requests,
            &tokio::runtime::Handle::current(),
        );
        assert!(play.chat_key_refresh_pending);

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(result) = results.try_recv() {
                    break result;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the fetch should be delivered");
        assert!(result.is_ok());
    }

    #[test]
    fn player_look_at_prefers_a_tracked_entity_anchor() {
        let mut entities = crate::entities::Entities::default();
        entities.insert_for_test(crate::entities::Entity::test_entity(
            42,
            "minecraft:zombie",
            Vec3::new(4.0, 64.0, 1.0),
        ));
        let look = |entity| cb::PlayerLookAt {
            from_anchor: 1,
            x: -1.0,
            y: -2.0,
            z: -3.0,
            entity,
        };

        let eyes = look_target(&entities, &look(Some((42, 1))));
        assert_eq!((eyes.x, eyes.z), (4.0, 1.0));
        assert!((eyes.y - (64.0 + 1.74)).abs() < 1e-6);

        let feet = look_target(&entities, &look(Some((42, 0))));
        assert_eq!(feet, Vec3::new(4.0, 64.0, 1.0));

        // A removed entity falls back to the packet's coordinates, as
        // vanilla's getPosition does.
        assert_eq!(
            look_target(&entities, &look(Some((99, 1)))),
            Vec3::new(-1.0, -2.0, -3.0)
        );
        assert_eq!(
            look_target(&entities, &look(None)),
            Vec3::new(-1.0, -2.0, -3.0)
        );
    }

    #[test]
    fn own_living_flags_are_metadata_index_eight() {
        let mut player = rapidbot_physics::Player::default();
        // Ticks frozen (ID 7, int) comes before the living flags (ID 8,
        // byte); the use bit is 1.
        let start = [7, 1, 0, 0, 0, 0, 8, 0, 1, 0xff];
        apply_own_entity_data(&mut player, &start).unwrap();
        assert!(player.using_item);

        let stop = [8, 0, 0, 0xff];
        apply_own_entity_data(&mut player, &stop).unwrap();
        assert!(!player.using_item);
    }
}
