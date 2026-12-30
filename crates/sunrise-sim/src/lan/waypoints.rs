//! The locator bar for remote players: ServerWaypointManager and
//! WaypointTransmitter's connections, for players (the transmitters vanilla has
//! by default: `waypoint_transmit_range` is 0 for every other entity).
//!
//! Vanilla updates a player's connections each time the player's position
//! changes (`Entity.setPosRaw`, then `ServerChunkCache.move`). The hub sees the
//! position once a tick, after the moves it handled, and updates from there:
//! the same packets, since a client sends one move a tick. Hiding (crouching,
//! invisibility, a carved pumpkin or a mob head worn) changes
//! `waypoint_transmit_range` and tracks or untracks the waypoint, as
//! `LivingEntity.onAttributeUpdated` does; joining or leaving a team remakes the
//! connections with the team's colour (`ServerScoreboard.updatePlayerWaypoint`).
use crate::fast_hash::FxHashMap as HashMap;
use sunrise_protocol::packets::play::{
    Clientbound as C, TrackedWaypoint, WaypointId, WaypointTarget, waypoint_operation,
};

/// `Player.createAttributes`: both waypoint ranges.
pub const PLAYER_RANGE: f64 = 6.0e7;
/// `WaypointTransmitter.REALLY_FAR_DISTANCE`.
const REALLY_FAR: f32 = 332.0;
/// `EntityAzimuthConnection.update`: half a degree.
const AZIMUTH_STEP: f32 = 0.008_726_646;

/// A team colour as the locator bar draws it (`Waypoint.Icon.cloneAndAssignStyle`:
/// `TeamColor.rgb()`, black lightened so it shows).
pub fn team_rgb(color: &str) -> Option<i32> {
    let rgb = match color {
        "black" => return Some(-13_619_152),
        "dark_blue" => 0x0000AA,
        "dark_green" => 0x00AA00,
        "dark_aqua" => 0x00AAAA,
        "dark_red" => 0xAA0000,
        "dark_purple" => 0xAA00AA,
        "gold" => 0xFFAA00,
        "gray" => 0xAAAAAA,
        "dark_gray" => 0x555555,
        "blue" => 0x5555FF,
        "green" => 0x55FF55,
        "aqua" => 0x55FFFF,
        "red" => 0xFF5555,
        "light_purple" => 0xFF55FF,
        "yellow" => 0xFFFF55,
        "white" => 0xFFFFFF,
        _ => return None,
    };
    Some(rgb)
}

/// Waypoint.Icon.
#[derive(Clone, Debug, PartialEq)]
pub struct Icon {
    /// The `waypoint_style_asset` key, an identifier from wherever it was set.
    pub style: sunrise_core::identifier::Identifier,
    pub color: Option<i32>,
}

impl Icon {
    /// `WaypointStyleAssets.DEFAULT`.
    pub fn default_style() -> sunrise_core::identifier::Identifier {
        static DEFAULT: std::sync::LazyLock<sunrise_core::identifier::Identifier> =
            std::sync::LazyLock::new(|| {
                sunrise_core::identifier::Identifier::parse("minecraft:default")
                    .expect("a valid identifier literal")
            });
        DEFAULT.clone()
    }
}

impl Default for Icon {
    fn default() -> Self {
        Self {
            style: Self::default_style(),
            color: None,
        }
    }
}

/// A player as the waypoint manager sees them this tick.
#[derive(Clone, Debug)]
pub struct Player {
    pub uuid: u128,
    /// The connection that receives the player's locator bar (None: the host,
    /// whose own game draws it).
    pub conn: Option<u32>,
    pub position: [f64; 3],
    pub spectator: bool,
    /// The effective `waypoint_transmit_range`, used when making connections.
    pub transmit_range: f64,
    /// The last tracking decision. An attribute write can change the range
    /// before `LivingEntity.refreshDirtyAttributes` changes this flag.
    pub transmitting: bool,
    pub receive_range: f64,
    /// `Entity.firstTick`: the player has not ticked since joining.
    pub first_tick: bool,
    /// The chunk view radius (`ChunkMap.getPlayerViewDistance`).
    pub view_distance: i32,
    /// The player's team and its colour (`TeamColor.rgb`).
    pub team: Option<(String, Option<i32>)>,
    /// The icon `/waypoint modify` set.
    pub icon: Icon,
}

impl Player {
    /// Copies fields from `source`, reusing any allocated team-name buffer.
    pub fn copy_from(&mut self, source: &Player) {
        self.uuid = source.uuid;
        self.conn = source.conn;
        self.position = source.position;
        self.spectator = source.spectator;
        self.transmit_range = source.transmit_range;
        self.transmitting = source.transmitting;
        self.receive_range = source.receive_range;
        self.first_tick = source.first_tick;
        self.view_distance = source.view_distance;
        match (&mut self.team, &source.team) {
            (Some((dst_name, dst_color)), Some((src_name, src_color))) => {
                dst_name.clone_from(src_name);
                *dst_color = *src_color;
            }
            (dst, src) => dst.clone_from(src),
        }
        self.icon.style = source.icon.style.clone();
        self.icon.color = source.icon.color;
    }
    fn block(&self) -> [i32; 3] {
        self.position.map(|v| v.floor() as i32)
    }
    /// `Entity.distanceTo`.
    fn distance_to(&self, other: &Player) -> f32 {
        let d2: f64 = (0..3)
            .map(|k| (self.position[k] - other.position[k]).powi(2))
            .sum();
        d2.sqrt() as f32
    }
}

type Slot = u32;

#[derive(Clone, Copy, Default)]
struct Geometry {
    block: [i32; 3],
    chunk: [i32; 2],
}

impl Geometry {
    fn of(p: &Player) -> Self {
        let block = p.block();
        let [x, _, z] = block;
        Self {
            block,
            chunk: [x >> 4, z >> 4],
        }
    }
}

#[derive(Clone, Copy)]
struct TickPlayer<'a> {
    p: &'a Player,
    geom: Geometry,
}

impl TickPlayer<'_> {
    fn block(&self) -> [i32; 3] {
        self.geom.block
    }
    fn chunk(&self) -> [i32; 2] {
        self.geom.chunk
    }
}

/// Dense slots for the UUIDs a manager has seen; slots of gone players are reused.
#[derive(Default)]
struct Slots {
    uuid_of: Vec<Option<u128>>,
    slot_of: HashMap<u128, Slot>,
    free: Vec<Slot>,
}

impl Slots {
    fn intern(&mut self, uuid: u128) -> Slot {
        if let Some(&slot) = self.slot_of.get(&uuid) {
            return slot;
        }
        let slot = match self.free.pop() {
            Some(slot) => {
                self.uuid_of[slot as usize] = Some(uuid);
                slot
            }
            None => {
                let slot = self.uuid_of.len() as Slot;
                self.uuid_of.push(Some(uuid));
                slot
            }
        };
        self.slot_of.insert(uuid, slot);
        slot
    }
    fn get(&self, uuid: u128) -> Option<Slot> {
        self.slot_of.get(&uuid).copied()
    }
    fn uuid(&self, slot: Slot) -> u128 {
        self.uuid_of[slot as usize].expect("live slot")
    }
    fn release(&mut self, uuid: u128) {
        if let Some(slot) = self.slot_of.remove(&uuid) {
            self.uuid_of[slot as usize] = None;
            self.free.push(slot);
        }
    }
    fn len(&self) -> usize {
        self.uuid_of.len()
    }
}

fn squared_distance(a: &Player, b: &Player) -> f64 {
    let dx = a.position[0] - b.position[0];
    let dy = a.position[1] - b.position[1];
    let dz = a.position[2] - b.position[2];
    dx * dx + dy * dy + dz * dz
}

fn exact_distance(a: &Player, b: &Player) -> f32 {
    a.distance_to(b)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Block([i32; 3]),
    Chunk([i32; 2]),
    Azimuth(f32),
}

#[derive(Clone, Debug)]
struct Connection {
    kind: Kind,
    icon: Icon,
}

/// What the manager remembers of a player between ticks.
struct Memo {
    position: [f64; 3],
    /// The centre of the player's ChunkTrackingView (`ChunkMap.move`).
    view_center: [i32; 2],
    transmitting: bool,
    team: Option<(String, Option<i32>)>,
    icon: Icon,
}

struct Cell {
    connection: Connection,
    order_pos: u32,
}

/// One receiver's connections, by source slot, in the order they were made: a remade
/// connection keeps its place, a broken one leaves it.
#[derive(Default)]
struct Row {
    cells: Vec<Option<Cell>>,
    order: Vec<Option<Slot>>,
    live: usize,
}

impl Row {
    fn get_mut(&mut self, source: Slot) -> Option<&mut Connection> {
        self.cells
            .get_mut(source as usize)?
            .as_mut()
            .map(|cell| &mut cell.connection)
    }
    fn put(&mut self, source: Slot, c: Connection) {
        let i = source as usize;
        if i >= self.cells.len() {
            self.cells.resize_with(i + 1, || None);
        }
        if let Some(cell) = &mut self.cells[i] {
            cell.connection = c;
            return;
        }
        let order_pos = self.order.len() as u32;
        self.order.push(Some(source));
        self.live += 1;
        self.cells[i] = Some(Cell {
            connection: c,
            order_pos,
        });
    }
    fn take(&mut self, source: Slot) -> Option<Connection> {
        let cell = self.cells.get_mut(source as usize)?.take()?;
        self.order[cell.order_pos as usize] = None;
        self.live -= 1;
        if self.order.len() > 16 && self.live * 2 < self.order.len() {
            self.compact();
        }
        Some(cell.connection)
    }
    fn compact(&mut self) {
        let mut write = 0;
        for read in 0..self.order.len() {
            if let Some(source) = self.order[read] {
                self.order[write] = Some(source);
                if let Some(cell) = &mut self.cells[source as usize] {
                    cell.order_pos = write as u32;
                }
                write += 1;
            }
        }
        self.order.truncate(write);
    }
    /// The sources, in the row's order.
    fn sources<'a>(self, slots: &'a Slots) -> impl Iterator<Item = u128> + 'a {
        self.order
            .into_iter()
            .flatten()
            .map(move |slot| slots.uuid(slot))
    }
}

/// A receiver's ChunkTrackingView: its centre and radius.
type View = Option<([i32; 2], i32)>;

/// ServerWaypointManager for one level.
#[derive(Default)]
pub struct Waypoints {
    /// The transmitters, in the order they were tracked.
    waypoints: Vec<u128>,
    /// The receivers, in the order they joined.
    players: Vec<u128>,
    /// Connections by receiver slot, then source slot.
    connections: Vec<Option<Row>>,
    memo: HashMap<u128, Memo>,
    /// The `locator_bar` game rule as last seen.
    enabled: Option<bool>,
    slots: Slots,
}

/// Reusable dense lookup arrays and buffers for [`Waypoints::tick_level_into`].
#[derive(Default)]
pub struct TickScratch {
    player_index: Vec<Option<u32>>,
    geometry: Vec<Geometry>,
    view: Vec<Option<([i32; 2], i32)>>,
    gone: Vec<u128>,
}

impl TickScratch {
    fn prepare(&mut self, slots: &mut Slots, players: &[Player]) {
        for p in players {
            slots.intern(p.uuid);
        }
        let n = slots.len();
        self.player_index.clear();
        self.player_index.resize(n, None);
        self.geometry.clear();
        self.geometry.resize(n, Geometry::default());
        self.view.clear();
        self.view.resize(n, None);
        self.gone.clear();
        for (i, p) in players.iter().enumerate() {
            let slot = slots.intern(p.uuid) as usize;
            self.player_index[slot] = Some(i as u32);
            self.geometry[slot] = Geometry::of(p);
        }
    }
}

/// What every row reads this tick: the players, read only.
struct Shared<'a> {
    players: &'a [Player],
    slots: &'a Slots,
    player_index: &'a [Option<u32>],
    geometry: &'a [Geometry],
    /// The connections of the players in other levels: one who just left this level is
    /// still told of the waypoints it loses (`removePlayer` disconnects them).
    away: &'a [(u128, u32)],
    /// Players a respawn replaced this tick: a new ServerPlayer, on its first tick.
    fresh: &'a [u128],
    enabled: bool,
}

/// One receiver's row as a connection to it changes: its view, and where its packets go.
struct Receiving<'r> {
    receiver: u128,
    view: View,
    row: &'r mut Row,
    out: &'r mut Vec<(u32, C)>,
}

impl<'a> Shared<'a> {
    fn player(&self, uuid: u128) -> Option<TickPlayer<'a>> {
        let slot = self.slots.get(uuid)? as usize;
        self.player_at_slot(slot)
    }
    fn player_at_slot(&self, slot: usize) -> Option<TickPlayer<'a>> {
        let index = self.player_index.get(slot).copied().flatten()? as usize;
        Some(TickPlayer {
            p: &self.players[index],
            geom: self.geometry[slot],
        })
    }
    fn present(&self, uuid: u128) -> bool {
        let Some(slot) = self.slots.get(uuid) else {
            return false;
        };
        self.player_index
            .get(slot as usize)
            .is_some_and(Option::is_some)
    }
    fn send(
        &self,
        out: &mut Vec<(u32, C)>,
        receiver: u128,
        source: u128,
        operation: i32,
        icon: &Icon,
        target: WaypointTarget,
    ) {
        let Some(conn) = self.player(receiver).and_then(|p| p.p.conn).or_else(|| {
            self.away
                .iter()
                .find(|(uuid, _)| *uuid == receiver)
                .map(|&(_, conn)| conn)
        }) else {
            return;
        };
        out.push((conn, waypoint(source, operation, icon, target)));
    }
    fn connect(&self, out: &mut Vec<(u32, C)>, receiver: u128, source: u128, c: &Connection) {
        let target = match c.kind {
            Kind::Block(p) => WaypointTarget::Block(p),
            Kind::Chunk(p) => WaypointTarget::Chunk(p),
            Kind::Azimuth(a) => WaypointTarget::Azimuth(a),
        };
        self.send(
            out,
            receiver,
            source,
            waypoint_operation::TRACK,
            &c.icon,
            target,
        );
    }
    /// `ClientboundTrackedWaypointPacket.removeWaypoint`: an empty waypoint with the null icon.
    fn disconnect(&self, out: &mut Vec<(u32, C)>, receiver: u128, source: u128) {
        self.send(
            out,
            receiver,
            source,
            waypoint_operation::UNTRACK,
            &Icon::default(),
            WaypointTarget::Empty,
        );
    }
    /// `ChunkTrackingView.isInViewDistance` of the receiver's view.
    fn chunk_visible(view: View, [x, z]: [i32; 2]) -> bool {
        let Some(([cx, cz], r)) = view else {
            return false;
        };
        let dx = i64::from(((x - cx).abs() - 1).max(0));
        let dz = i64::from(((z - cz).abs() - 1).max(0));
        dx * dx + dz * dz < i64::from(r) * i64::from(r)
    }
    /// `WaypointTransmitter.doesSourceIgnoreReceiver`.
    fn ignores(source: &TickPlayer, receiver: &TickPlayer) -> bool {
        let (s, r) = (source.p, receiver.p);
        if r.spectator {
            return false;
        }
        if s.spectator {
            return true;
        }
        let range = s.transmit_range.min(r.receive_range);
        // Squared-distance fast path away from the f32 rounding band of the range.
        if range.is_finite() && range >= 1.0e-3 {
            let sq = squared_distance(s, r);
            if sq.is_finite() {
                let margin = range * 1.0e-4;
                let lo = range - margin;
                let hi = range + margin;
                if lo > 0.0 {
                    let lo_sq = lo * lo;
                    let hi_sq = hi * hi;
                    if hi_sq.is_finite() {
                        if sq < lo_sq {
                            return false;
                        }
                        if sq > hi_sq {
                            return true;
                        }
                    }
                }
            }
        }
        f64::from(exact_distance(s, r)) >= range
    }
    fn really_far(source: &TickPlayer, receiver: &TickPlayer) -> bool {
        let (s, r) = (source.p, receiver.p);
        let sq = squared_distance(s, r);
        if sq.is_finite() {
            let threshold = f64::from(REALLY_FAR);
            let margin = threshold * 1.0e-4;
            let lo = threshold - margin;
            let hi = threshold + margin;
            if sq < lo * lo {
                return false;
            }
            if sq > hi * hi {
                return true;
            }
        }
        exact_distance(s, r) > REALLY_FAR
    }
    /// `EntityAzimuthConnection`: the angle of the receiver seen from the source,
    /// `Mth.atan2` of the offset turned clockwise.
    fn azimuth(source: &TickPlayer, receiver: &TickPlayer) -> f32 {
        let d = [0, 1, 2].map(|k| receiver.p.position[k] - source.p.position[k]);
        sunrise_core::geometry::trig::atan2(d[0], -d[2]) as f32
    }
    /// The source and the receiver, if both are in the level this tick.
    fn pair(&self, source: u128, receiver: u128) -> Option<(TickPlayer<'a>, TickPlayer<'a>)> {
        Some((self.player(source)?, self.player(receiver)?))
    }
    /// `LivingEntity.makeWaypointConnectionWith`.
    fn make(&self, view: View, (s, r): (TickPlayer<'a>, TickPlayer<'a>)) -> Option<Connection> {
        let sp = s.p;
        if sp.first_tick
            || self.fresh.contains(&sp.uuid)
            || sp.uuid == r.p.uuid
            || Self::ignores(&s, &r)
        {
            return None;
        }
        // Waypoint.Icon.cloneAndAssignStyle: the icon's colour, else the team's.
        let mut icon = sp.icon.clone();
        if icon.color.is_none() {
            icon.color = sp.team.as_ref().and_then(|t| t.1);
        }
        let kind = if Self::really_far(&s, &r) {
            Kind::Azimuth(Self::azimuth(&s, &r))
        } else if !Self::chunk_visible(view, s.chunk()) {
            Kind::Chunk(s.chunk())
        } else {
            Kind::Block(s.block())
        };
        Some(Connection { kind, icon })
    }
    /// `Connection.isBroken` for each kind.
    fn broken(&self, view: View, c: &Connection, (s, r): (TickPlayer<'a>, TickPlayer<'a>)) -> bool {
        match c.kind {
            Kind::Block(last) => {
                let now = s.block();
                (0..3).map(|k| (now[k] - last[k]).abs()).sum::<i32>() > 1 || Self::ignores(&s, &r)
            }
            Kind::Chunk(last) => {
                let now = s.chunk();
                let moved = (now[0] - last[0]).abs().max((now[1] - last[1]).abs());
                moved > 1 || Self::ignores(&s, &r) || Self::chunk_visible(view, last)
            }
            Kind::Azimuth(_) => {
                Self::ignores(&s, &r)
                    || Self::chunk_visible(view, s.chunk())
                    || !Self::really_far(&s, &r)
            }
        }
    }
    /// `Connection.update`: the packet when the waypoint moved.
    fn update(
        out: &mut Vec<(u32, C)>,
        c: &mut Connection,
        (s, r): (TickPlayer<'a>, TickPlayer<'a>),
    ) {
        let target = match &mut c.kind {
            Kind::Block(last) => {
                let now = s.block();
                if now == *last {
                    return;
                }
                *last = now;
                WaypointTarget::Block(now)
            }
            Kind::Chunk(last) => {
                let now = s.chunk();
                if now == *last {
                    return;
                }
                *last = now;
                WaypointTarget::Chunk(now)
            }
            Kind::Azimuth(last) => {
                let now = Self::azimuth(&s, &r);
                if (now - *last).abs() <= AZIMUTH_STEP {
                    return;
                }
                *last = now;
                WaypointTarget::Azimuth(now)
            }
        };
        if let Some(conn) = r.p.conn {
            out.push((
                conn,
                waypoint(s.p.uuid, waypoint_operation::UPDATE, &c.icon, target),
            ));
        }
    }

    /// `createConnection` on the receiver's row.
    fn create_connection(&self, to: &mut Receiving, source: u128, source_slot: Slot) {
        let pair = self.pair(source, to.receiver);
        self.create_connection_with_pair(to, source, source_slot, pair);
    }
    fn create_connection_with_pair(
        &self,
        to: &mut Receiving,
        source: u128,
        source_slot: Slot,
        pair: Option<(TickPlayer<'a>, TickPlayer<'a>)>,
    ) {
        let receiver = to.receiver;
        if receiver == source || !self.enabled {
            return;
        }
        match pair.and_then(|pair| self.make(to.view, pair)) {
            Some(c) => {
                self.connect(to.out, receiver, source, &c);
                to.row.put(source_slot, c);
            }
            None => {
                if to.row.take(source_slot).is_some() {
                    self.disconnect(to.out, receiver, source);
                }
            }
        }
    }
    /// The receiver's connection to the source updated in its place
    /// (`updateConnection`), or made if it has none (`createConnection`).
    fn update_or_create(&self, to: &mut Receiving, source: u128, source_slot: Slot) {
        let pair = self.pair(source, to.receiver);
        self.update_pair(to, source, source_slot, pair);
    }
    /// [`Self::update_or_create`] for a `pair` already looked up. Returns whether calling it again
    /// does nothing while the players and the receiver's view stay as they are.
    fn update_pair(
        &self,
        to: &mut Receiving,
        source: u128,
        source_slot: Slot,
        pair: Option<(TickPlayer<'a>, TickPlayer<'a>)>,
    ) -> bool {
        let receiver = to.receiver;
        if receiver == source || !self.enabled {
            return true;
        }
        let c = match to.row.get_mut(source_slot) {
            Some(c) => c,
            None => {
                self.create_connection_with_pair(to, source, source_slot, pair);
                let Some(c) = to.row.get_mut(source_slot) else {
                    return true;
                };
                return Self::settled(to.view, c, pair);
            }
        };
        // A connection to a player who isn't in the level is broken.
        if let Some(pair) = pair
            && !self.broken(to.view, c, pair)
        {
            Self::update(to.out, c, pair);
            return Self::settled(to.view, c, Some(pair));
        }
        match pair.and_then(|pair| self.make(to.view, pair)) {
            Some(new) => {
                self.connect(to.out, receiver, source, &new);
                *c = new;
                Self::settled(to.view, c, pair)
            }
            None => {
                self.disconnect(to.out, receiver, source);
                to.row.take(source_slot);
                true
            }
        }
    }
    /// Whether a connection just made or updated is neither broken nor moved by the same players and view:
    /// a chunk one is not while its source's chunk is out of view, nor an azimuth one.
    fn settled(view: View, c: &Connection, pair: Option<(TickPlayer<'a>, TickPlayer<'a>)>) -> bool {
        match c.kind {
            Kind::Block(_) => true,
            Kind::Chunk(at) => !Self::chunk_visible(view, at),
            Kind::Azimuth(_) => pair.is_some_and(|(s, _)| !Self::chunk_visible(view, s.chunk())),
        }
    }
}

fn waypoint(source: u128, operation: i32, icon: &Icon, target: WaypointTarget) -> C {
    C::TrackedWaypoint(TrackedWaypoint {
        operation,
        id: WaypointId::Uuid(source),
        style: icon.style.clone(),
        color: icon.color,
        target,
    })
}

/// One tick's players, the receivers' views, and the packets for their connections.
struct Tick<'a> {
    s: Shared<'a>,
    view: &'a mut [Option<([i32; 2], i32)>],
    out: &'a mut Vec<(u32, C)>,
}

impl Tick<'_> {
    fn disconnect(&mut self, receiver: u128, source: u128) {
        self.s.disconnect(self.out, receiver, source);
    }
}

/// A player who moved this tick, as each receiver's row meets the move
/// ([`Waypoints::moves_by_receiver`]).
struct Move {
    uuid: u128,
    /// It ticked since joining: its waypoint and its own connections are updated.
    ticked: bool,
    /// Its place in the tracked waypoints, if it transmits: every receiver's connection to it is updated.
    waypoint: Option<usize>,
    receives: bool,
    /// Its view's new centre, when it changed chunk.
    new_view: View,
}

/// Players at which the moves are worked out by receiver.
const MOVES_BY_RECEIVER: usize = 8;
/// Connections (receivers times waypoints) from which the tick pool shares the receivers.
const PARALLEL_CONNECTIONS: usize = 64 * 1024;

impl Waypoints {
    fn row_mut(&mut self, slot: Slot) -> &mut Row {
        let i = slot as usize;
        if i >= self.connections.len() {
            self.connections.resize_with(i + 1, || None);
        }
        self.connections[i].get_or_insert_with(Row::default)
    }
    /// The receiver's row, its view and the tick's packets.
    fn with_row(&mut self, t: &mut Tick, receiver: u128, f: impl FnOnce(&Shared, &mut Receiving)) {
        let Some(slot) = t.s.slots.get(receiver) else {
            return;
        };
        let view = t.view.get(slot as usize).copied().flatten();
        let row = self.row_mut(slot);
        let mut to = Receiving {
            receiver,
            view,
            row,
            out: t.out,
        };
        f(&t.s, &mut to);
    }
    fn take(&mut self, receiver: Slot, source: Slot) -> Option<Connection> {
        self.connections
            .get_mut(receiver as usize)?
            .as_mut()?
            .take(source)
    }
    /// `createConnection`.
    fn create_connection(&mut self, t: &mut Tick, receiver: u128, source: u128) {
        let Some(source_slot) = t.s.slots.get(source) else {
            return;
        };
        self.with_row(t, receiver, |s, to| {
            s.create_connection(to, source, source_slot)
        });
    }
    fn update_or_create(&mut self, t: &mut Tick, receiver: u128, source: u128) {
        let Some(source_slot) = t.s.slots.get(source) else {
            return;
        };
        self.with_row(t, receiver, |s, to| {
            s.update_or_create(to, source, source_slot)
        });
    }
    /// `trackWaypoint`.
    fn track(&mut self, t: &mut Tick, source: u128) {
        if !self.waypoints.contains(&source) {
            self.waypoints.push(source);
        }
        for k in 0..self.players.len() {
            let receiver = self.players[k];
            self.create_connection(t, receiver, source);
        }
    }
    /// `updateWaypoint`.
    fn update_waypoint(&mut self, t: &mut Tick, source: u128) {
        if !self.waypoints.contains(&source) {
            return;
        }
        // Connections change; the players don't.
        for k in 0..self.players.len() {
            self.update_or_create(t, self.players[k], source);
        }
    }
    /// `untrackWaypoint`.
    fn untrack(&mut self, t: &mut Tick, source: u128) {
        let source_slot = t.s.slots.get(source);
        if let Some(source_slot) = source_slot {
            for k in 0..self.players.len() {
                let receiver = self.players[k];
                let Some(receiver_slot) = t.s.slots.get(receiver) else {
                    continue;
                };
                if self.take(receiver_slot, source_slot).is_some() {
                    t.disconnect(receiver, source);
                }
            }
        }
        self.waypoints.retain(|w| *w != source);
    }
    /// `addPlayer`.
    fn add_player(&mut self, t: &mut Tick, player: u128, transmitting: bool) {
        if !self.players.contains(&player) {
            self.players.push(player);
        }
        for k in 0..self.waypoints.len() {
            let source = self.waypoints[k];
            self.create_connection(t, player, source);
        }
        if transmitting {
            self.track(t, player);
        }
    }
    /// `updatePlayer`.
    fn update_player(&mut self, t: &mut Tick, player: u128) {
        // Connections change; the waypoints don't.
        for k in 0..self.waypoints.len() {
            self.update_or_create(t, player, self.waypoints[k]);
        }
    }
    /// `removePlayer`.
    fn remove_player(&mut self, t: &mut Tick, player: u128) {
        let Some(player_slot) = t.s.slots.get(player) else {
            self.untrack(t, player);
            self.players.retain(|p| *p != player);
            return;
        };
        if let Some(row) = self
            .connections
            .get_mut(player_slot as usize)
            .and_then(Option::take)
        {
            let s = &t.s;
            let out = &mut *t.out;
            for source in row.sources(s.slots) {
                s.disconnect(out, player, source);
            }
        }
        self.untrack(t, player);
        self.players.retain(|p| *p != player);
    }
    /// `breakAllConnections`.
    fn break_all(&mut self, t: &mut Tick) {
        for k in 0..self.players.len() {
            let receiver = self.players[k];
            let Some(receiver_slot) = t.s.slots.get(receiver) else {
                continue;
            };
            if let Some(row) = self
                .connections
                .get_mut(receiver_slot as usize)
                .and_then(Option::take)
            {
                let s = &t.s;
                let out = &mut *t.out;
                for source in row.sources(s.slots) {
                    s.disconnect(out, receiver, source);
                }
            }
        }
        self.connections.clear();
    }

    /// `LivingEntity.onAttributeUpdated`: change this transmitter's tracking
    /// now, before the next attribute or movement can change it again.
    pub fn set_transmitting(
        &mut self,
        players: &[Player],
        source: u128,
        transmitting: bool,
        locator_bar: bool,
    ) -> Vec<(u32, C)> {
        let Some(memo) = self.memo.get_mut(&source) else {
            // addPlayer will establish the connections on joining.
            return Vec::new();
        };
        memo.transmitting = transmitting;
        let mut slots = std::mem::take(&mut self.slots);
        for p in players {
            slots.intern(p.uuid);
        }
        for &p in &self.players {
            slots.intern(p);
        }
        for &w in &self.waypoints {
            slots.intern(w);
        }
        let n = slots.len();
        let mut player_index = vec![None; n];
        let mut geometry = vec![Geometry::default(); n];
        for (i, p) in players.iter().enumerate() {
            let slot = slots.intern(p.uuid) as usize;
            player_index[slot] = Some(i as u32);
            geometry[slot] = Geometry::of(p);
        }
        let mut view = vec![None; n];
        for p in players {
            if let Some(memo) = self.memo.get(&p.uuid) {
                let slot = slots.intern(p.uuid) as usize;
                view[slot] = Some((memo.view_center, p.view_distance));
            }
        }
        let mut out = Vec::new();
        {
            let mut t = Tick {
                s: Shared {
                    players,
                    slots: &slots,
                    player_index: &player_index,
                    geometry: &geometry,
                    away: &[],
                    fresh: &[],
                    enabled: locator_bar,
                },
                view: &mut view,
                out: &mut out,
            };
            if transmitting {
                self.track(&mut t, source);
            } else {
                self.untrack(&mut t, source);
            }
        }
        self.slots = slots;
        out
    }

    /// One tick: players who left, joined, moved, hid or changed team, and the
    /// `locator_bar` game rule. `respawned` players are removed and added again,
    /// as `PlayerList.respawn` replaces the ServerPlayer. Returns the packets for
    /// each connection.
    pub fn tick(
        &mut self,
        players: &[Player],
        respawned: &[u128],
        locator_bar: bool,
    ) -> Vec<(u32, C)> {
        self.tick_level(players, &[], respawned, locator_bar)
    }

    /// [`Self::tick`] for one level of several: `away` are the connections of the players
    /// in the other levels, for the untracks owed to one who has just left this one.
    ///
    /// Each connection's packets go to its receiver, so only their order for each receiver
    /// matters: the packets of different receivers may come out interleaved differently
    /// (the moves worked out by receiver), each receiver's never.
    pub fn tick_level(
        &mut self,
        players: &[Player],
        away: &[(u128, u32)],
        respawned: &[u128],
        locator_bar: bool,
    ) -> Vec<(u32, C)> {
        let mut scratch = TickScratch::default();
        let mut out = Vec::new();
        self.tick_level_into(
            players,
            away,
            respawned,
            locator_bar,
            &mut scratch,
            &mut out,
        );
        out
    }

    /// [`Self::tick_level`] reusing `scratch` and appending packets to `out`.
    pub fn tick_level_into(
        &mut self,
        players: &[Player],
        away: &[(u128, u32)],
        respawned: &[u128],
        locator_bar: bool,
        scratch: &mut TickScratch,
        out: &mut Vec<(u32, C)>,
    ) {
        self.tick_with_into(
            players,
            away,
            respawned,
            locator_bar,
            MOVES_BY_RECEIVER,
            scratch,
            out,
        );
    }

    /// [`Self::tick_level`], the moves worked out by receiver from `by_receiver` players on.
    #[cfg(test)]
    fn tick_with(
        &mut self,
        players: &[Player],
        away: &[(u128, u32)],
        respawned: &[u128],
        locator_bar: bool,
        by_receiver: usize,
    ) -> Vec<(u32, C)> {
        let mut scratch = TickScratch::default();
        let mut out = Vec::new();
        self.tick_with_into(
            players,
            away,
            respawned,
            locator_bar,
            by_receiver,
            &mut scratch,
            &mut out,
        );
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn tick_with_into(
        &mut self,
        players: &[Player],
        away: &[(u128, u32)],
        respawned: &[u128],
        locator_bar: bool,
        by_receiver: usize,
        scratch: &mut TickScratch,
        out: &mut Vec<(u32, C)>,
    ) {
        let mut slots = std::mem::take(&mut self.slots);
        for &p in &self.players {
            slots.intern(p);
        }
        for &w in &self.waypoints {
            slots.intern(w);
        }
        scratch.prepare(&mut slots, players);
        {
            let mut t = Tick {
                s: Shared {
                    players,
                    slots: &slots,
                    player_index: &scratch.player_index,
                    geometry: &scratch.geometry,
                    away,
                    fresh: respawned,
                    enabled: locator_bar,
                },
                view: &mut scratch.view,
                out,
            };
            // Vanilla reads the rule when it connects; changing it breaks or remakes
            // every connection (MinecraftServer.onGameRuleChanged).
            let was = self.enabled.replace(locator_bar);
            for (uuid, memo) in &self.memo {
                if let Some(p) = t.s.player(*uuid) {
                    let slot = t.s.slots.get(*uuid).expect("memo has a slot") as usize;
                    t.view[slot] = Some((memo.view_center, p.p.view_distance));
                }
            }
            // Players who left, and the ServerPlayer a respawn replaced.
            scratch.gone.extend(
                self.players
                    .iter()
                    .copied()
                    .filter(|uuid| !t.s.present(*uuid) || respawned.contains(uuid)),
            );
            for &uuid in &scratch.gone {
                self.remove_player(&mut t, uuid);
                self.memo.remove(&uuid);
            }
            if was == Some(true) && !locator_bar {
                self.break_all(&mut t);
            }
            // Players who joined (PlayerList.placeNewPlayer: addPlayer).
            for p in players {
                if self.memo.contains_key(&p.uuid) {
                    continue;
                }
                let center = Geometry::of(p).chunk;
                let slot = t.s.slots.get(p.uuid).expect("player has a slot") as usize;
                t.view[slot] = Some((center, p.view_distance));
                let transmitting = p.transmitting;
                self.memo.insert(
                    p.uuid,
                    Memo {
                        position: p.position,
                        view_center: center,
                        transmitting,
                        team: p.team.clone(),
                        icon: p.icon.clone(),
                    },
                );
                if p.receive_range > 0.0 {
                    self.add_player(&mut t, p.uuid, transmitting);
                } else if transmitting {
                    self.track(&mut t, p.uuid);
                }
            }
            if was == Some(false) && locator_bar {
                for k in 0..self.players.len() {
                    let player = self.players[k];
                    self.update_player(&mut t, player);
                }
            }
            // Nobody hid, showed or changed team or icon: the moves alone, worked out by receiver.
            if players.len() >= by_receiver
                && players.iter().all(|p| {
                    let memo = &self.memo[&p.uuid];
                    p.transmitting == memo.transmitting
                        && p.team == memo.team
                        && p.icon == memo.icon
                })
            {
                self.moves_by_receiver(&mut t, players);
            } else {
                for p in players {
                    let memo = &self.memo[&p.uuid];
                    // Entity.setPosRaw, then ServerChunkCache.move.
                    if memo.position != p.position {
                        let center = Geometry::of(p).chunk;
                        let moved_view = memo.view_center != center;
                        let transmitting = memo.transmitting;
                        self.memo.get_mut(&p.uuid).unwrap().position = p.position;
                        if !p.first_tick {
                            if transmitting {
                                self.update_waypoint(&mut t, p.uuid);
                            }
                            if p.receive_range > 0.0 {
                                self.update_player(&mut t, p.uuid);
                            }
                        }
                        if moved_view {
                            self.memo.get_mut(&p.uuid).unwrap().view_center = center;
                            let slot = t.s.slots.get(p.uuid).expect("player has a slot") as usize;
                            t.view[slot] = Some((center, p.view_distance));
                        }
                        if p.receive_range > 0.0 {
                            self.update_player(&mut t, p.uuid);
                        }
                    }
                    // LivingEntity.onAttributeUpdated(WAYPOINT_TRANSMIT_RANGE).
                    let transmitting = p.transmitting;
                    if transmitting != self.memo[&p.uuid].transmitting {
                        self.memo.get_mut(&p.uuid).unwrap().transmitting = transmitting;
                        if transmitting {
                            self.track(&mut t, p.uuid);
                        } else {
                            self.untrack(&mut t, p.uuid);
                        }
                    }
                    // ServerScoreboard: a team joined, left or recoloured remakes the connections.
                    if p.team != self.memo[&p.uuid].team {
                        self.memo.get_mut(&p.uuid).unwrap().team = p.team.clone();
                        for k in 0..self.players.len() {
                            let receiver = self.players[k];
                            self.create_connection(&mut t, receiver, p.uuid);
                        }
                    }
                    // `WaypointCommand.mutateIcon`: a changed icon is untracked, then
                    // tracked again, whatever the transmit range.
                    if p.icon != self.memo[&p.uuid].icon {
                        self.memo.get_mut(&p.uuid).unwrap().icon = p.icon.clone();
                        self.untrack(&mut t, p.uuid);
                        self.track(&mut t, p.uuid);
                    }
                }
            }
        }
        for &uuid in &scratch.gone {
            if self.memo.contains_key(&uuid) {
                continue;
            }
            let Some(slot) = slots.get(uuid) else {
                continue;
            };
            let referenced = self
                .connections
                .iter()
                .flatten()
                .any(|row| row.cells.get(slot as usize).is_some_and(|c| c.is_some()));
            if !referenced {
                slots.release(uuid);
            }
        }
        self.slots = slots;
    }

    /// The moves loop of [`Self::tick_with_into`] when nobody hid, showed or changed team or icon, row by
    /// row: a move changes the connections to the player who moved (in every receiver's row)
    /// and that player's own row, and a row reads only itself, its receiver's view and the
    /// players. So each receiver meets the moves in the loop's order on its own, passing over a
    /// connection an earlier one already settled, and its packets come out as the loop sends them.
    fn moves_by_receiver(&mut self, t: &mut Tick, players: &[Player]) {
        let mut moves = Vec::new();
        for player in players {
            let memo = self
                .memo
                .get_mut(&player.uuid)
                .expect("every player has a memo");
            if memo.position == player.position {
                continue;
            }
            memo.position = player.position;
            let chunk = Geometry::of(player).chunk;
            let moved_view = memo.view_center != chunk;
            if moved_view {
                memo.view_center = chunk;
            }
            moves.push(Move {
                uuid: player.uuid,
                ticked: !player.first_tick,
                waypoint: memo
                    .transmitting
                    .then(|| self.waypoints.iter().position(|w| *w == player.uuid))
                    .flatten(),
                receives: player.receive_range > 0.0,
                new_view: moved_view.then_some((chunk, player.view_distance)),
            });
        }
        if moves.is_empty() {
            return;
        }
        // Every row a move reaches: the receivers', and those of movers who receive but aren't
        // listed as receivers (`updatePlayer` runs on their own row all the same).
        struct Job {
            receiver: u128,
            slot: Slot,
            listed: bool,
            view: View,
            row: Row,
            out: Vec<(u32, C)>,
        }
        let mut jobs: Vec<Job> = self
            .players
            .iter()
            .map(|&receiver| (receiver, true))
            .chain(
                moves
                    .iter()
                    .filter(|m| m.receives && !self.players.contains(&m.uuid))
                    .map(|m| (m.uuid, false)),
            )
            .map(|(receiver, listed)| {
                let slot = t.s.slots.get(receiver).expect("receiver has a slot");
                Job {
                    receiver,
                    slot,
                    listed,
                    view: t.view.get(slot as usize).copied().flatten(),
                    row: self
                        .connections
                        .get_mut(slot as usize)
                        .and_then(Option::take)
                        .unwrap_or_default(),
                    out: Vec::new(),
                }
            })
            .collect();
        let (s, moves) = (&t.s, &moves);
        let sources: Vec<_> = self
            .waypoints
            .iter()
            .map(|&w| {
                let slot = s.slots.get(w).expect("waypoint has a slot");
                (w, slot, s.player_at_slot(slot as usize))
            })
            .collect();
        let work = |job: &mut Job, settled: &mut Vec<bool>, out: &mut Vec<(u32, C)>| {
            let receiver = s.player_at_slot(job.slot as usize);
            settled.clear();
            settled.resize(sources.len(), false);
            let mut to = Receiving {
                receiver: job.receiver,
                view: job.view,
                row: &mut job.row,
                out,
            };
            let update = |to: &mut Receiving, settled: &mut [bool], at: usize| {
                if !settled[at] {
                    let (source, slot, player) = sources[at];
                    settled[at] = s.update_pair(to, source, slot, player.zip(receiver));
                }
            };
            for m in moves {
                if m.uuid != job.receiver {
                    // `updateWaypoint`: this receiver's connection to the mover.
                    if let Some(at) = m.waypoint
                        && job.listed
                        && m.ticked
                    {
                        update(&mut to, settled, at);
                    }
                    continue;
                }
                // `updatePlayer` before and after the view follows the move.
                if m.ticked && m.receives {
                    for at in 0..sources.len() {
                        update(&mut to, settled, at);
                    }
                }
                if m.new_view.is_some() {
                    to.view = m.new_view;
                    settled.fill(false);
                }
                if m.receives {
                    for at in 0..sources.len() {
                        update(&mut to, settled, at);
                    }
                }
            }
        };
        if jobs.len() * sources.len() < PARALLEL_CONNECTIONS {
            let mut settled = Vec::new();
            for job in &mut jobs {
                work(job, &mut settled, &mut *t.out);
            }
        } else {
            crate::parallel::par_chunks_mut(&mut jobs, 32, |jobs| {
                let mut settled = Vec::new();
                for job in jobs {
                    let mut out = Vec::new();
                    work(job, &mut settled, &mut out);
                    job.out = out;
                }
            });
        }
        for job in jobs {
            t.out.extend(job.out);
            let i = job.slot as usize;
            if i >= self.connections.len() {
                self.connections.resize_with(i + 1, || None);
            }
            self.connections[i] = Some(job.row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(uuid: u128, conn: u32, position: [f64; 3]) -> Player {
        Player {
            uuid,
            conn: Some(conn),
            position,
            spectator: false,
            transmit_range: PLAYER_RANGE,
            transmitting: true,
            receive_range: PLAYER_RANGE,
            first_tick: false,
            view_distance: 4,
            team: None,
            icon: Icon::default(),
        }
    }

    /// The packets to `conn`, as (operation, target).
    fn to(out: &[(u32, C)], conn: u32) -> Vec<(i32, WaypointTarget)> {
        out.iter()
            .filter(|(c, _)| *c == conn)
            .map(|(_, p)| match p {
                C::TrackedWaypoint(w) => (w.operation, w.target),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_new_player_shows_once_it_moves() {
        let mut w = Waypoints::default();
        let a = player(1, 10, [0.5, 100.0, 0.5]);
        let mut b = player(2, 20, [5.5, 100.0, 0.5]);
        b.first_tick = true;
        w.tick(std::slice::from_ref(&a), &[], true);
        let out = w.tick(&[a.clone(), b.clone()], &[], true);
        // B gets A at once; A sees nothing of B while B hasn't ticked.
        assert_eq!(to(&out, 20), [(0, WaypointTarget::Block([0, 100, 0]))]);
        assert!(to(&out, 10).is_empty());
        b.first_tick = false;
        assert!(w.tick(&[a.clone(), b.clone()], &[], true).is_empty());
        b.position[0] += 1.0;
        let out = w.tick(&[a.clone(), b.clone()], &[], true);
        assert_eq!(to(&out, 10), [(0, WaypointTarget::Block([6, 100, 0]))]);
        // One block: an update. Three: a new connection. Out of view: a chunk.
        b.position[0] += 1.0;
        let out = w.tick(&[a.clone(), b.clone()], &[], true);
        assert_eq!(to(&out, 10), [(2, WaypointTarget::Block([7, 100, 0]))]);
        b.position[0] += 3.0;
        let out = w.tick(&[a.clone(), b.clone()], &[], true);
        assert_eq!(to(&out, 10), [(0, WaypointTarget::Block([10, 100, 0]))]);
        b.position[0] = 100.5;
        let out = w.tick(&[a.clone(), b.clone()], &[], true);
        assert_eq!(to(&out, 10), [(0, WaypointTarget::Chunk([6, 0]))]);
        // Really far: an angle.
        b.position[0] = 1000.5;
        let out = w.tick(&[a.clone(), b.clone()], &[], true);
        assert!(matches!(
            to(&out, 10)[..],
            [(0, WaypointTarget::Azimuth(_))]
        ));
        // Hidden: untracked; the rule off: every connection broken.
        b.transmit_range = 0.0;
        b.transmitting = false;
        let out = w.tick(&[a.clone(), b.clone()], &[], true);
        assert_eq!(to(&out, 10), [(1, WaypointTarget::Empty)]);
        let out = w.tick(&[a.clone(), b.clone()], &[], false);
        assert_eq!(to(&out, 20), [(1, WaypointTarget::Empty)]);
        assert!(to(&out, 10).is_empty());
        // Leaving untracks what was left.
        let out = w.tick(&[a.clone(), b.clone()], &[], true);
        assert!(matches!(
            to(&out, 20)[..],
            [(0, WaypointTarget::Azimuth(_))]
        ));
        let out = w.tick(&[b.clone()], &[], true);
        assert_eq!(to(&out, 20), [(1, WaypointTarget::Empty)]);
    }

    /// What a connection to `source` shows, as (operation, style, colour).
    fn icons(out: &[(u32, C)], conn: u32) -> Vec<(i32, String, Option<i32>)> {
        out.iter()
            .filter(|(c, _)| *c == conn)
            .map(|(_, p)| match p {
                C::TrackedWaypoint(w) => (w.operation, w.style.to_string(), w.color),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_changed_icon_is_untracked_and_tracked_again_for_whoever_sees_it() {
        let (a, mut b) = (
            player(1, 10, [0.5, 64.0, 0.5]),
            player(2, 20, [4.5, 64.0, 0.5]),
        );
        let mut w = Waypoints::default();
        let out = w.tick(&[a.clone(), b.clone()], &[], true);
        assert_eq!(
            icons(&out, 10),
            [(0, "minecraft:default".into(), None)],
            "A sees B's default icon"
        );
        assert!(w.tick(&[a.clone(), b.clone()], &[], true).is_empty());

        b.icon = Icon {
            style: sunrise_core::identifier::Identifier::parse("example:flag").unwrap(),
            color: Some(0x12_34AB),
        };
        let out = w.tick(&[a.clone(), b.clone()], &[], true);
        assert_eq!(
            icons(&out, 10),
            [
                (
                    waypoint_operation::UNTRACK,
                    "minecraft:default".into(),
                    None
                ),
                (
                    waypoint_operation::TRACK,
                    "example:flag".into(),
                    Some(0x12_34AB)
                ),
            ]
        );
        // B's own bar shows A as before: B's icon is not A's.
        assert!(icons(&out, 20).is_empty());
        assert!(w.tick(&[a.clone(), b.clone()], &[], true).is_empty());

        // The icon is the player's own, not their team's colour, once it has one.
        b.team = Some(("red".into(), Some(0xFF5555)));
        let out = w.tick(&[a.clone(), b.clone()], &[], true);
        assert_eq!(
            icons(&out, 10).last(),
            Some(&(
                waypoint_operation::TRACK,
                "example:flag".into(),
                Some(0x12_34AB)
            ))
        );
    }

    #[test]
    fn a_hidden_players_changed_icon_shows_nobody_anything() {
        let (a, mut b) = (
            player(1, 10, [0.5, 64.0, 0.5]),
            player(2, 20, [4.5, 64.0, 0.5]),
        );
        b.transmit_range = 0.0;
        b.transmitting = false;
        let mut w = Waypoints::default();
        w.tick(&[a.clone(), b.clone()], &[], true);
        b.icon.style = sunrise_core::identifier::Identifier::parse("example:flag").unwrap();
        assert!(w.tick(&[a.clone(), b.clone()], &[], true).is_empty());
        // Showing again carries the new style.
        b.transmit_range = PLAYER_RANGE;
        b.transmitting = true;
        let out = w.tick(&[a, b], &[], true);
        assert_eq!(
            icons(&out, 10),
            [(waypoint_operation::TRACK, "example:flag".into(), None)]
        );
    }

    #[test]
    fn a_player_leaving_the_level_loses_its_waypoints() {
        let (a, b) = (
            player(1, 10, [0.5, 64.0, 0.5]),
            player(2, 20, [4.5, 64.0, 0.5]),
        );
        let mut w = Waypoints::default();
        w.tick(&[a.clone(), b.clone()], &[], true);
        let mut moved = b.clone();
        moved.position = [5.5, 64.0, 0.5];
        w.tick(&[a.clone(), moved], &[], true);
        // B goes to another level: A loses B, and B (reached through `away`) loses A.
        let out = w.tick_level(std::slice::from_ref(&a), &[(2, 20)], &[], true);
        assert_eq!(
            to(&out, 10),
            vec![(waypoint_operation::UNTRACK, WaypointTarget::Empty)]
        );
        assert_eq!(
            to(&out, 20),
            vec![(waypoint_operation::UNTRACK, WaypointTarget::Empty)]
        );
    }

    /// Each connection's packets as bytes, in the order it is sent them.
    fn by_conn(out: &[(u32, C)]) -> std::collections::BTreeMap<u32, Vec<Vec<u8>>> {
        let mut by = std::collections::BTreeMap::<u32, Vec<Vec<u8>>>::new();
        for (conn, packet) in out {
            by.entry(*conn).or_default().push(packet.encode());
        }
        by
    }

    /// The moves worked out by receiver give every connection the bytes the one loop gives,
    /// in its order: crowds walking, crossing chunks and going far, with joins, leaves,
    /// respawns, hiding, team changes, spectators and the rule switched (which take the loop).
    #[test]
    #[ignore = "daily"]
    fn moves_by_receiver_match_the_loop() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut sent = 0;
        for level in 0..16 {
            let (mut serial, mut by_receiver) = (Waypoints::default(), Waypoints::default());
            let count = 2 + next(60) as u32;
            let spread = [4.0, 40.0, 400.0, 4000.0][level % 4];
            let mut players: Vec<Player> = (0..count)
                .map(|i| {
                    let mut p = player(
                        u128::from(i) * 7 + 1,
                        100 + i,
                        [
                            (next(1000) as f64 / 1000.0 - 0.5) * spread,
                            64.0,
                            (next(1000) as f64 / 1000.0 - 0.5) * spread,
                        ],
                    );
                    p.view_distance = 2 + next(10) as i32;
                    p.first_tick = next(4) == 0;
                    p
                })
                .collect();
            let mut joined = count;
            for tick in 0..30 {
                let mut respawned = Vec::new();
                let calm = tick % 3 != 0;
                for p in &mut players {
                    p.first_tick = p.first_tick && next(3) == 0;
                    if next(4) != 0 {
                        let step = if next(20) == 0 { spread } else { 1.5 };
                        p.position[0] += (next(1000) as f64 / 1000.0 - 0.5) * step;
                        p.position[2] += (next(1000) as f64 / 1000.0 - 0.5) * step;
                    }
                    if !calm {
                        match next(40) {
                            0 => {
                                p.transmitting = !p.transmitting;
                                p.transmit_range = if !p.transmitting { 0.0 } else { PLAYER_RANGE }
                            }
                            1 => p.team = Some(("red".into(), team_rgb("red"))),
                            2 => p.team = None,
                            3 => p.spectator = !p.spectator,
                            4 => respawned.push(p.uuid),
                            _ => {}
                        }
                    }
                }
                if !calm && next(3) == 0 && players.len() > 2 {
                    players.remove(next(players.len() as u64) as usize);
                }
                if !calm && next(3) == 0 {
                    joined += 1;
                    let mut p = player(u128::from(joined) * 7 + 1, 100 + joined, [0.5, 64.0, 0.5]);
                    p.first_tick = true;
                    players.push(p);
                }
                let rule = calm || next(10) != 0;
                let a = serial.tick_with(&players, &[], &respawned, rule, usize::MAX);
                let b = by_receiver.tick_with(&players, &[], &respawned, rule, 0);
                sent += a.len();
                assert_eq!(by_conn(&a), by_conn(&b), "level {level}, tick {tick}");
            }
        }
        assert!(
            sent > 4_000,
            "the crowds were sent their waypoints ({sent})"
        );
    }

    #[test]
    fn a_crowd_sees_a_changed_icon() {
        let mut waypoints = Waypoints::default();
        let mut players: Vec<Player> = (0..40)
            .map(|i| player(u128::from(i) + 1, i, [f64::from(i), 64.0, 0.5]))
            .collect();
        waypoints.tick(&players, &[], true);
        for p in &mut players {
            p.position[0] += 1.0;
        }
        waypoints.tick(&players, &[], true);
        players[0].icon.color = Some(0x12_3456);
        let out = waypoints.tick(&players, &[], true);
        assert_eq!(
            out.len(),
            2 * 39,
            "every other player loses and gets it again"
        );
    }

    #[test]
    fn team_colours() {
        assert_eq!(team_rgb("red"), Some(0xFF5555));
        assert_eq!(team_rgb("black"), Some(0xFF30_3030_u32 as i32));
        assert_eq!(team_rgb("reset"), None);
    }

    fn encode_stream(out: &[(u32, C)]) -> Vec<(u32, Vec<u8>)> {
        out.iter().map(|(c, p)| (*c, p.encode())).collect()
    }

    fn expected_packet(
        conn: u32,
        source: u128,
        operation: i32,
        target: WaypointTarget,
    ) -> (u32, Vec<u8>) {
        (
            conn,
            C::TrackedWaypoint(TrackedWaypoint {
                operation,
                id: WaypointId::Uuid(source),
                style: sunrise_core::identifier::Identifier::parse("minecraft:default").unwrap(),
                color: None,
                target,
            })
            .encode(),
        )
    }

    #[test]
    fn tick_level_into_matches_tick_level_and_allocates_nothing_steady_state() {
        let mut reused = Waypoints::default();
        let mut scratch = TickScratch::default();
        let mut out = Vec::with_capacity(16);

        let a = player(1, 10, [0.5, 64.0, 0.5]);
        let mut b = player(2, 20, [4.5, 64.0, 0.5]);
        let mut c = player(3, 30, [10.5, 64.0, 0.5]);

        // Join A and B: B receives A, then A receives B.
        out.clear();
        reused.tick_level_into(
            &[a.clone(), b.clone()],
            &[],
            &[],
            true,
            &mut scratch,
            &mut out,
        );
        assert_eq!(
            encode_stream(&out),
            vec![
                expected_packet(
                    20,
                    1,
                    waypoint_operation::TRACK,
                    WaypointTarget::Block([0, 64, 0])
                ),
                expected_packet(
                    10,
                    2,
                    waypoint_operation::TRACK,
                    WaypointTarget::Block([4, 64, 0])
                ),
            ]
        );

        // Join C: C receives A and B in order, then A and B receive C.
        out.clear();
        reused.tick_level_into(
            &[a.clone(), b.clone(), c.clone()],
            &[],
            &[],
            true,
            &mut scratch,
            &mut out,
        );
        assert_eq!(
            encode_stream(&out),
            vec![
                expected_packet(
                    30,
                    1,
                    waypoint_operation::TRACK,
                    WaypointTarget::Block([0, 64, 0])
                ),
                expected_packet(
                    30,
                    2,
                    waypoint_operation::TRACK,
                    WaypointTarget::Block([4, 64, 0])
                ),
                expected_packet(
                    10,
                    3,
                    waypoint_operation::TRACK,
                    WaypointTarget::Block([10, 64, 0])
                ),
                expected_packet(
                    20,
                    3,
                    waypoint_operation::TRACK,
                    WaypointTarget::Block([10, 64, 0])
                ),
            ]
        );

        // Duplicate UUID preserves last-entry-wins semantics (first entry would break and emit TRACK [9,64,0]).
        let mut b_first = b.clone();
        b_first.position = [9.5, 64.0, 0.5];
        let mut b_last = b.clone();
        b_last.position = [5.5, 64.0, 0.5];
        let dup_slice = [a.clone(), b_first, b_last.clone(), c.clone()];
        out.clear();
        reused.tick_level_into(&dup_slice, &[], &[], true, &mut scratch, &mut out);
        assert_eq!(
            encode_stream(&out),
            vec![
                expected_packet(
                    10,
                    2,
                    waypoint_operation::UPDATE,
                    WaypointTarget::Block([5, 64, 0])
                ),
                expected_packet(
                    30,
                    2,
                    waypoint_operation::UPDATE,
                    WaypointTarget::Block([5, 64, 0])
                ),
            ]
        );
        b = b_last;

        // Warmed steady-state move tick emits exact UPDATE packets with zero allocations.
        b.position = [6.5, 64.0, 0.5];
        let steady_warm = [a.clone(), b.clone(), c.clone()];
        out.clear();
        reused.tick_level_into(&steady_warm, &[], &[], true, &mut scratch, &mut out);
        assert_eq!(
            encode_stream(&out),
            vec![
                expected_packet(
                    10,
                    2,
                    waypoint_operation::UPDATE,
                    WaypointTarget::Block([6, 64, 0])
                ),
                expected_packet(
                    30,
                    2,
                    waypoint_operation::UPDATE,
                    WaypointTarget::Block([6, 64, 0])
                ),
            ]
        );

        b.position = [7.5, 64.0, 0.5];
        let steady = [a.clone(), b.clone(), c.clone()];
        out.clear();
        let ((), counts) = sunrise_threads::allocation_probe::measure(|| {
            reused.tick_level_into(&steady, &[], &[], true, &mut scratch, &mut out);
        });
        assert_eq!(
            encode_stream(&out),
            vec![
                expected_packet(
                    10,
                    2,
                    waypoint_operation::UPDATE,
                    WaypointTarget::Block([7, 64, 0])
                ),
                expected_packet(
                    30,
                    2,
                    waypoint_operation::UPDATE,
                    WaypointTarget::Block([7, 64, 0])
                ),
            ]
        );
        assert_eq!(
            counts.calls, 0,
            "steady-state tick_level_into allocated: {counts:?}"
        );

        // Leave with away connection for B and respawn for C emit exact untracks then C tracking A.
        c.position = [11.5, 64.0, 0.5];
        let after_leave = [a.clone(), c.clone()];
        out.clear();
        reused.tick_level_into(&after_leave, &[(2, 20)], &[3], true, &mut scratch, &mut out);
        assert_eq!(
            encode_stream(&out),
            vec![
                expected_packet(20, 1, waypoint_operation::UNTRACK, WaypointTarget::Empty),
                expected_packet(20, 3, waypoint_operation::UNTRACK, WaypointTarget::Empty),
                expected_packet(10, 2, waypoint_operation::UNTRACK, WaypointTarget::Empty),
                expected_packet(30, 2, waypoint_operation::UNTRACK, WaypointTarget::Empty),
                expected_packet(30, 1, waypoint_operation::UNTRACK, WaypointTarget::Empty),
                expected_packet(10, 3, waypoint_operation::UNTRACK, WaypointTarget::Empty),
                expected_packet(
                    30,
                    1,
                    waypoint_operation::TRACK,
                    WaypointTarget::Block([0, 64, 0])
                ),
            ]
        );
    }

    #[test]
    fn row_keeps_insertion_order_and_packs_holes() {
        let mut slots = Slots::default();
        let sources: Vec<Slot> = (0..24).map(|i| slots.intern(i as u128 + 1)).collect();
        let mut row = Row::default();
        let make = |tag: u8| Connection {
            kind: Kind::Block([i32::from(tag), 64, 0]),
            icon: Icon::default(),
        };
        for (i, &slot) in sources.iter().enumerate() {
            row.put(slot, make(i as u8));
        }
        // Remaking in place keeps the original position.
        row.put(sources[5], make(99));
        assert_eq!(
            row.order.iter().flatten().copied().collect::<Vec<_>>(),
            sources
        );
        assert_eq!(
            row.get_mut(sources[5]).unwrap().kind,
            Kind::Block([99, 64, 0])
        );

        // Removing past the hole threshold packs the row and preserves survivor order.
        for &slot in &sources[..13] {
            assert!(row.take(slot).is_some());
        }
        assert_eq!(row.live, 11);
        assert_eq!(row.order.len(), 11, "holes were packed");
        let expected: Vec<(Slot, u8)> = sources
            .iter()
            .copied()
            .enumerate()
            .skip(13)
            .map(|(i, slot)| (slot, i as u8))
            .collect();
        assert_eq!(
            row.order.iter().flatten().copied().collect::<Vec<_>>(),
            expected.iter().map(|&(slot, _)| slot).collect::<Vec<_>>()
        );
        for &(slot, tag) in &expected {
            assert_eq!(
                row.get_mut(slot).unwrap().kind,
                Kind::Block([i32::from(tag), 64, 0])
            );
        }

        // A reused slot appends at the end and removal keeps skipping tombstones.
        row.put(sources[0], make(42));
        assert_eq!(row.order.last().copied().flatten(), Some(sources[0]));
        for &(slot, _) in &expected {
            assert!(row.take(slot).is_some());
        }
        assert!(row.take(sources[0]).is_some());
        assert_eq!(row.live, 0);
        assert!(row.take(sources[0]).is_none());
        assert_eq!(row.sources(&slots).count(), 0);
    }

    #[test]
    fn slots_release_and_reuse_slots() {
        let mut slots = Slots::default();
        let a = slots.intern(11);
        let b = slots.intern(22);
        assert_ne!(a, b);
        slots.release(11);
        assert_eq!(slots.get(11), None);
        assert_eq!(slots.intern(33), a, "the freed slot is reused first");
        assert_eq!(slots.uuid(a), 33);
        assert_eq!(slots.len(), 2);
    }

    #[test]
    fn distance_boundaries_follow_f32_semantics() {
        let mut cases = Vec::new();
        let deltas = [
            -0.02, -1.0e-3, -1.0e-4, -1.0e-5, -1.0e-6, -1.0e-7, 0.0, 1.0e-7, 1.0e-6, 1.0e-5,
            1.0e-4, 1.0e-3, 0.02,
        ];
        for center in [1.0_f64, 10.0, 64.0, 100.0, 332.0] {
            for &delta in &deltas {
                cases.push((center, center + delta, 0.0, 0.0));
            }
        }
        for &delta in &deltas {
            cases.push((PLAYER_RANGE, 332.0 + delta, 0.0, 0.0));
            let diagonal = (332.0 + delta) / 2.0_f64.sqrt();
            cases.push((PLAYER_RANGE, diagonal, diagonal, 0.0));
        }
        for (range, distance, y, z) in cases {
            let mut a = player(1, 10, [0.0, 64.0, 0.0]);
            let mut b = player(2, 20, [distance, 64.0 + y, z]);
            a.transmit_range = range;
            a.receive_range = range;
            b.transmit_range = range;
            b.receive_range = range;
            let mut w = Waypoints::default();
            let out = w.tick(&[a, b], &[], true);
            let d = (distance * distance + y * y + z * z).sqrt() as f32;
            let ignored = f64::from(d) >= range;
            if ignored {
                assert!(out.is_empty(), "range {range}, distance {distance}");
                continue;
            }
            assert_eq!(
                to(&out, 10)[0].0,
                waypoint_operation::TRACK,
                "range {range}, distance {distance}"
            );
            assert_eq!(
                to(&out, 20)[0].0,
                waypoint_operation::TRACK,
                "range {range}, distance {distance}"
            );
            assert_eq!(
                matches!(to(&out, 10)[0].1, WaypointTarget::Azimuth(_)),
                d > REALLY_FAR,
                "really-far boundary at distance {distance}"
            );
        }
    }

    #[test]
    fn mass_spectator_and_level_change_disconnect_correctly() {
        let n = 24usize;
        let mut w = Waypoints::default();
        let mut players: Vec<Player> = (0..n)
            .map(|i| {
                let mut p = player(
                    i as u128 + 1,
                    i as u32,
                    [(i % 6) as f64 + 0.5, 64.0, (i / 6) as f64 + 0.5],
                );
                p.view_distance = 4;
                p
            })
            .collect();
        w.tick(&players, &[], true);
        assert!(w.tick(&players, &[], true).is_empty());

        // Half switch to spectator and move within their block: non-spectator receivers lose them.
        for p in players.iter_mut().step_by(2) {
            p.spectator = true;
            p.position[0] += 0.25;
        }
        let out = w.tick(&players, &[], true);
        let spectators = n / 2;
        assert_eq!(out.len(), spectators * spectators);
        for (conn, packet) in &out {
            let C::TrackedWaypoint(packet) = packet else {
                panic!("unexpected packet");
            };
            assert_eq!(packet.operation, waypoint_operation::UNTRACK);
            assert_eq!(packet.target, WaypointTarget::Empty);
            assert!(!players[*conn as usize].spectator);
        }
        assert!(w.tick(&players, &[], true).is_empty());

        // Everyone changes level in one tick: each row disconnects all of its sources.
        let held: usize = w.connections.iter().flatten().map(|row| row.live).sum();
        let away: Vec<(u128, u32)> = players.iter().map(|p| (p.uuid, p.conn.unwrap())).collect();
        let out = w.tick_level(&[], &away, &[], true);
        assert_eq!(out.len(), held);
        for (_, packet) in &out {
            let C::TrackedWaypoint(packet) = packet else {
                panic!("unexpected packet");
            };
            assert_eq!(packet.operation, waypoint_operation::UNTRACK);
            assert_eq!(packet.target, WaypointTarget::Empty);
        }
        assert!(w.connections.iter().all(Option::is_none));
        assert_eq!(w.players.len(), 0);
        assert_eq!(w.waypoints.len(), 0);

        // Rejoining rebuilds every connection once nobody is a spectator.
        for p in &mut players {
            p.spectator = false;
        }
        let out = w.tick(&players, &[], true);
        assert_eq!(out.len(), n * (n - 1));
        assert!(out.iter().all(|(_, p)| matches!(
            p,
            C::TrackedWaypoint(packet) if packet.operation == waypoint_operation::TRACK
        )));
    }

    fn median(values: &mut [u64]) -> u64 {
        values.sort_unstable();
        values[values.len() / 2]
    }

    fn benchmark_players(count: usize, spread: bool) -> Vec<Player> {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        (0..count)
            .map(|i| {
                let position = if spread {
                    [next(320) as f64 - 160.0, 64.0, next(320) as f64 - 160.0]
                } else {
                    [(i % 16) as f64 + 0.5, 64.0, (i / 16) as f64 + 0.5]
                };
                let mut p = player(i as u128 + 1, i as u32, position);
                p.view_distance = 4;
                p
            })
            .collect()
    }

    fn advance_bench(players: &mut [Player], _tick: usize, _spread: bool) {
        for (i, p) in players.iter_mut().enumerate() {
            let speed = 0.25 + (i % 4) as f64 * 0.0625;
            p.position[0] += if i % 2 == 0 { speed } else { -speed };
        }
    }

    fn report_bench(name: &str, packets: usize, mut samples: Vec<u64>, round_medians: Vec<u64>) {
        let per_round_median = median(&mut round_medians.clone());
        let mut spread_rounds = round_medians.clone();
        spread_rounds.sort_unstable();
        let median_ns = median(&mut samples);
        println!(
            "WAYPOINTS_BENCH {}",
            serde_json::json!({
                "case": name,
                "implementation": "after",
                "median_ns_per_tick": median_ns,
                "round_median_ns": per_round_median,
                "round_min_ns": spread_rounds[0],
                "round_max_ns": spread_rounds[spread_rounds.len() - 1],
                "round_medians_ns": round_medians,
                "packets": packets,
            })
        );
    }

    #[test]
    #[ignore = "performance measurement; requires SUNRISE_SEND_BENCH=1 on an idle machine"]
    fn waypoints_send_benchmark() {
        if std::env::var("SUNRISE_SEND_BENCH").as_deref() != Ok("1") {
            eprintln!("Not measuring: explicitly set SUNRISE_SEND_BENCH=1 on an idle machine.");
            return;
        }
        use std::time::Instant;
        for (name, count, spread) in [
            ("crowded-100", 100usize, false),
            ("crowded-200", 200, false),
            ("crowded-250", 250, false),
            ("spread-250", 250, true),
        ] {
            let mut round_medians = Vec::new();
            let mut all_samples = Vec::new();
            let mut packets = 0usize;
            for _round in 0..7 {
                let mut players = benchmark_players(count, spread);
                let mut w = Waypoints::default();
                let mut scratch = TickScratch::default();
                let mut out = Vec::new();
                let mut samples = Vec::with_capacity(20);
                for tick in 0..10 {
                    advance_bench(&mut players, tick, spread);
                    out.clear();
                    w.tick_level_into(&players, &[], &[], true, &mut scratch, &mut out);
                    let _ = std::hint::black_box(out.len());
                }
                for tick in 10..30 {
                    advance_bench(&mut players, tick, spread);
                    out.clear();
                    let started = Instant::now();
                    w.tick_level_into(&players, &[], &[], true, &mut scratch, &mut out);
                    samples.push(started.elapsed().as_nanos() as u64);
                    packets += out.len();
                    let _ = std::hint::black_box(out.len());
                }
                assert!(packets > 0, "the scene must send packets");
                round_medians.push(median(&mut samples));
                all_samples.extend(samples);
            }
            report_bench(name, packets / 7 / 20, all_samples, round_medians);
        }
        for (name, spectator) in [("mass-spectator-250", true), ("mass-leave-250", false)] {
            let mut round_medians = Vec::new();
            let mut all_samples = Vec::new();
            let mut packets = 0usize;
            for _round in 0..21 {
                let mut players = benchmark_players(250, false);
                let mut w = Waypoints::default();
                let mut scratch = TickScratch::default();
                let mut out = Vec::new();
                for tick in 0..10 {
                    advance_bench(&mut players, tick, false);
                    out.clear();
                    w.tick_level_into(&players, &[], &[], true, &mut scratch, &mut out);
                }
                if spectator {
                    advance_bench(&mut players, 10, false);
                    for p in players.iter_mut().step_by(2) {
                        p.spectator = true;
                    }
                }
                let away: Vec<(u128, u32)> = if spectator {
                    Vec::new()
                } else {
                    players.iter().map(|p| (p.uuid, p.conn.unwrap())).collect()
                };
                out.clear();
                let started = Instant::now();
                if spectator {
                    w.tick_level_into(&players, &[], &[], true, &mut scratch, &mut out);
                } else {
                    w.tick_level_into(&[], &away, &[], true, &mut scratch, &mut out);
                }
                let elapsed = started.elapsed().as_nanos() as u64;
                assert!(!out.is_empty(), "the transition must send packets");
                packets += out.len();
                let _ = std::hint::black_box(out.len());
                round_medians.push(elapsed);
                all_samples.push(elapsed);
            }
            report_bench(name, packets / 21, all_samples, round_medians);
        }
    }
}
