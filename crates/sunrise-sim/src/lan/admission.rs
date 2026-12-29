use super::{LoginStage, NetEvent, Shared};
use crate::fast_hash::FxHashMap;
use std::{
    io,
    net::SocketAddr,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use sunrise_core::nbt::Tag;
use sunrise_protocol::{
    connection::{ConnReader, Socket},
    text::translatable,
};

const WAKE: mio::Token = mio::Token(0);
const PEER: mio::Token = mio::Token(1);
const SLOW_LOGIN: Duration = Duration::from_secs(30);
pub(super) const DUPLICATE_LOGIN: &str = "multiplayer.disconnect.duplicate_login";
pub(super) const SHUTDOWN: &str = "multiplayer.disconnect.server_shutdown";

#[derive(Default)]
pub(super) struct Admission {
    placed: Vec<Placed>,
    pending: FxHashMap<u32, Pending>,                 // LOOKUP
    waiters: FxHashMap<u32, (u128, Arc<mio::Waker>)>, // LOOKUP
    next_generation: u64,
}

struct Placed {
    conn: u32,
    uuid: u128,
    name: String,
    generation: u64,
}

struct Pending {
    uuid: u128,
    name: String,
    phase: PendingPhase,
    expected: Option<Instant>,
    generation: u64,
    superseded: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingPhase {
    WaitingForLeave,
    Configuring,
    Held,
}

pub(super) struct LoginAttempt {
    pub(super) conn: u32,
    generation: u64,
    shared: Arc<Shared>,
}

impl Drop for LoginAttempt {
    fn drop(&mut self) {
        let mut state = self.shared.admission.lock().unwrap();
        state.waiters.remove(&self.conn);
        let pending = match state.pending.get(&self.conn) {
            Some(pending)
                if pending.generation == self.generation && pending.phase != PendingPhase::Held =>
            {
                state.pending.remove(&self.conn)
            }
            _ => None,
        };
        drop(state);
        self.shared.restore_expectation(pending);
    }
}

impl Shared {
    fn login_gate(
        &self,
        stage: LoginStage,
        address: SocketAddr,
        uuid: u128,
        name: &str,
    ) -> Option<Tag> {
        self.config
            .gate
            .as_ref()
            .and_then(|gate| gate(stage, address, uuid, name))
    }

    pub(super) fn is_stopping(&self) -> bool {
        self.shutting_down.load(Ordering::Relaxed)
    }

    fn eligibility(
        &self,
        state: &Admission,
        own: Option<u32>,
        name: &str,
        gate: Option<Tag>,
        bypasses_limit: bool,
        replacing_uuid: Option<u128>,
    ) -> Option<Tag> {
        if self.is_stopping() {
            return Some(translatable(SHUTDOWN, &[]));
        }
        if self.is_singleplayer_owner(name)
            && (state
                .placed
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(name))
                || state.pending.iter().any(|(&conn, p)| {
                    Some(conn) != own && !p.superseded && p.name.eq_ignore_ascii_case(name)
                }))
        {
            return Some(translatable("multiplayer.disconnect.name_taken", &[]));
        }
        if gate.is_some() {
            return gate;
        }
        let taken = state.login_slots_taken(own, replacing_uuid);
        (taken >= self.max_players() && !bypasses_limit)
            .then(|| translatable("multiplayer.disconnect.server_full", &[]))
    }

    fn bypasses_player_limit(&self, uuid: u128) -> bool {
        self.config
            .bypasses_limit
            .as_ref()
            .is_some_and(|bypass| bypass(uuid))
    }

    #[allow(dead_code)]
    pub(super) fn verify_login(
        self: &Arc<Self>,
        conn: u32,
        address: SocketAddr,
        uuid: u128,
        name: &str,
    ) -> Result<(LoginAttempt, Vec<u32>), Tag> {
        if self.is_stopping() {
            return Err(translatable(SHUTDOWN, &[]));
        }
        let gate = self.login_gate(LoginStage::Verification, address, uuid, name);
        let bypass = self.bypasses_player_limit(uuid);
        let mut state = self.admission.lock().unwrap();
        if let Some(reason) = self.eligibility(&state, None, name, gate, bypass, Some(uuid)) {
            return Err(reason);
        }
        let generation = state.mint_generation();
        let mut victims = Vec::new();
        for placed in &state.placed {
            if placed.uuid == uuid {
                victims.push(placed.conn);
            }
        }
        for (&conn, pending) in state.pending.iter_mut() {
            if pending.uuid == uuid && !pending.superseded {
                pending.superseded = true;
                if pending.phase == PendingPhase::Held {
                    victims.push(conn);
                }
            }
        }
        victims.sort_unstable();
        victims.dedup();
        let phase = if victims.is_empty() {
            PendingPhase::Configuring
        } else {
            PendingPhase::WaitingForLeave
        };
        state.pending.insert(
            conn,
            Pending {
                uuid,
                name: name.to_owned(),
                phase,
                expected: None,
                generation,
                superseded: false,
            },
        );
        state.wake_waiters(|profile| profile == uuid);
        Ok((
            LoginAttempt {
                conn,
                generation,
                shared: self.clone(),
            },
            victims,
        ))
    }

    /// ServerConfigurationPacketListenerImpl.handleConfigurationFinished, on the gameplay thread.
    pub fn configuration_refusal(
        &self,
        conn: u32,
        address: SocketAddr,
        uuid: u128,
        name: &str,
    ) -> Option<Tag> {
        let gate = self.login_gate(LoginStage::ConfigurationFinished, address, uuid, name);
        let bypass = self.bypasses_player_limit(uuid);
        let state = self.admission.lock().unwrap();
        if self.is_stopping() {
            return Some(translatable(SHUTDOWN, &[]));
        }
        let owner = state.pending.get(&conn).is_some_and(|pending| {
            pending.uuid == uuid
                && pending.phase == PendingPhase::Configuring
                && !pending.superseded
                && state.owner_generation(uuid) == Some(pending.generation)
        });
        if !owner
            || state
                .placed
                .iter()
                .any(|p| p.uuid == uuid && p.conn != conn)
            || state
                .pending
                .iter()
                .any(|(&other, p)| other != conn && p.uuid == uuid && !p.superseded)
        {
            return Some(translatable(DUPLICATE_LOGIN, &[]));
        }
        self.eligibility(&state, Some(conn), name, gate, bypass, None)
    }

    pub(super) fn hold_player(&self, conn: u32) -> bool {
        let mut state = self.admission.lock().unwrap();
        let Some(pending) = state.pending.get(&conn) else {
            return true;
        };
        if pending.superseded || pending.phase != PendingPhase::Configuring {
            return false;
        }
        let (uuid, generation) = (pending.uuid, pending.generation);
        if state.owner_generation(uuid) != Some(generation) {
            if let Some(pending) = state.pending.get_mut(&conn) {
                pending.superseded = true;
            }
            return false;
        }
        if let Some(pending) = state.pending.get_mut(&conn) {
            pending.phase = PendingPhase::Held;
            pending.expected = None;
            true
        } else {
            false
        }
    }

    pub(super) fn place_player(&self, conn: u32, uuid: u128, name: String) -> bool {
        let mut state = self.admission.lock().unwrap();
        if let Some(pending) = state.pending.get(&conn) {
            if pending.superseded
                || pending.uuid != uuid
                || !matches!(
                    pending.phase,
                    PendingPhase::Configuring | PendingPhase::Held
                )
            {
                return false;
            }
            let generation = pending.generation;
            if state.owner_generation(uuid) != Some(generation) {
                if let Some(pending) = state.pending.get_mut(&conn) {
                    pending.superseded = true;
                }
                return false;
            }
            state.pending.remove(&conn);
            if state
                .placed
                .iter()
                .any(|p| p.uuid == uuid && p.conn == conn)
            {
                if let Some(placed) = state.placed.iter_mut().find(|p| p.conn == conn) {
                    placed.name = name;
                    placed.generation = generation;
                }
            } else {
                state.placed.retain(|p| p.uuid != uuid || p.conn == conn);
                state.placed.push(Placed {
                    conn,
                    uuid,
                    name,
                    generation,
                });
            }
            return true;
        }
        if let Some(placed) = state.placed.iter_mut().find(|p| p.conn == conn) {
            if placed.uuid != uuid {
                return false;
            }
            placed.name = name;
            return true;
        }
        let generation = state.mint_generation();
        state.placed.retain(|p| p.uuid != uuid || p.conn == conn);
        state.placed.push(Placed {
            conn,
            uuid,
            name,
            generation,
        });
        true
    }

    /// Release this connection's admission only after gameplay has attempted its saves.
    pub fn finish_leave(&self, conn: u32) {
        self.finish_leave_session(conn, None);
    }

    pub fn finish_leave_generation(&self, conn: u32, generation: u64) {
        self.finish_leave_session(conn, Some(generation));
    }

    fn finish_leave_session(&self, conn: u32, generation: Option<u64>) {
        let mut state = self.admission.lock().unwrap();
        let matches =
            |generation_of: u64| generation.is_none_or(|expected| expected == generation_of);
        let pending = match state.pending.get(&conn) {
            Some(pending) if matches(pending.generation) => state.pending.remove(&conn),
            _ => None,
        };
        let mut removed_uuid = pending.as_ref().map(|p| p.uuid);
        if let Some(i) = state
            .placed
            .iter()
            .position(|p| p.conn == conn && matches(p.generation))
        {
            removed_uuid = Some(state.placed.remove(i).uuid);
        }
        if let Some(uuid) = removed_uuid {
            state.wake_waiters(|profile| profile == uuid);
        }
        drop(state);
        self.restore_expectation(pending);
    }

    fn restore_expectation(&self, pending: Option<Pending>) {
        if let Some(pending) = pending
            && let Some(deadline) = pending.expected
            && let Some(table) = &self.config.arrivals
        {
            table.lock().unwrap_or_else(|e| e.into_inner()).put_back(
                pending.uuid,
                deadline,
                Instant::now(),
            );
        }
    }

    pub fn refuse_logins(&self) {
        let state = self.admission.lock().unwrap();
        self.shutting_down.store(true, Ordering::Relaxed);
        state.wake_waiters(|_| true);
    }

    pub fn online(&self) -> usize {
        self.admission.lock().unwrap().placed.len()
    }

    pub(super) fn online_profiles(&self) -> Vec<(u128, String)> {
        self.admission
            .lock()
            .unwrap()
            .placed
            .iter()
            .map(|p| (p.uuid, p.name.clone()))
            .collect()
    }

    pub(super) fn login_slots_taken(&self) -> usize {
        self.admission.lock().unwrap().login_slots_taken(None, None)
    }
}

impl Admission {
    fn mint_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        if self.next_generation == 0 {
            self.next_generation = 1;
        }
        self.next_generation
    }

    fn owner_generation(&self, uuid: u128) -> Option<u64> {
        self.placed
            .iter()
            .filter(|p| p.uuid == uuid)
            .map(|p| p.generation)
            .chain(
                self.pending
                    .values()
                    .filter(|p| p.uuid == uuid && !p.superseded)
                    .map(|p| p.generation),
            )
            .max()
    }

    fn uuid_blocked(&self, uuid: u128) -> bool {
        self.placed.iter().any(|p| p.uuid == uuid)
            || self
                .pending
                .values()
                .any(|p| p.uuid == uuid && p.phase == PendingPhase::Held)
    }

    fn login_slots_taken(&self, own: Option<u32>, replacing_uuid: Option<u128>) -> usize {
        let placed = self
            .placed
            .iter()
            .filter(|p| replacing_uuid != Some(p.uuid))
            .count();
        let pending = self
            .pending
            .iter()
            .filter(|(conn, p)| {
                Some(**conn) != own
                    && !p.superseded
                    && p.phase != PendingPhase::WaitingForLeave
                    && replacing_uuid != Some(p.uuid)
            })
            .count();
        placed + pending
    }

    fn wake_waiters(&self, matches: impl Fn(u128) -> bool) {
        // ORDER-FREE: each matching waiter wakes independently
        for (uuid, wake) in self.waiters.values() {
            if matches(*uuid) {
                let _ = wake.wake();
            }
        }
    }
}

pub(super) enum LoginWait {
    Ready,
    Gone,
    Refused(Tag),
}

impl LoginAttempt {
    pub(super) fn take_expectation(&self, uuid: u128) -> bool {
        let Some(table) = &self.shared.config.arrivals else {
            return false;
        };
        let expected = table
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_until(uuid, Instant::now());
        let mut state = self.shared.admission.lock().unwrap();
        if let Some(pending) = state.pending.get_mut(&self.conn)
            && pending.generation == self.generation
            && !pending.superseded
        {
            pending.expected = expected;
            return expected.is_some();
        }
        drop(state);
        if let Some(deadline) = expected {
            table.lock().unwrap_or_else(|e| e.into_inner()).put_back(
                uuid,
                deadline,
                Instant::now(),
            );
        }
        false
    }

    pub(super) fn wait_for_leave(
        &self,
        uuid: u128,
        victims: Vec<u32>,
        reader: &ConnReader,
    ) -> io::Result<LoginWait> {
        {
            let mut state = self.shared.admission.lock().unwrap();
            if self.shared.is_stopping() {
                return Ok(LoginWait::Refused(translatable(SHUTDOWN, &[])));
            }
            let Some(pending) = state.pending.get(&self.conn) else {
                return Ok(LoginWait::Refused(translatable(DUPLICATE_LOGIN, &[])));
            };
            if pending.uuid != uuid || pending.generation != self.generation || pending.superseded {
                return Ok(LoginWait::Refused(translatable(DUPLICATE_LOGIN, &[])));
            }
            if !state.uuid_blocked(uuid) {
                if let Some(pending) = state.pending.get_mut(&self.conn) {
                    pending.phase = PendingPhase::Configuring;
                }
                return Ok(LoginWait::Ready);
            }
        }
        let mut poll = mio::Poll::new()?;
        let wake = Arc::new(mio::Waker::new(poll.registry(), WAKE)?);
        self.shared
            .admission
            .lock()
            .unwrap()
            .waiters
            .insert(self.conn, (uuid, wake.clone()));
        if !victims.is_empty()
            && self
                .shared
                .events
                .send(NetEvent::Duplicate(victims))
                .is_err()
        {
            return Ok(LoginWait::Gone);
        }
        let result = match reader.clone_socket().map_err(io::Error::other)? {
            Socket::Tcp(socket) => {
                let restore = socket.try_clone()?;
                socket.set_nonblocking(true)?;
                let mut socket = mio::net::TcpStream::from_std(socket);
                let result = (|| {
                    poll.registry()
                        .register(&mut socket, PEER, mio::Interest::READABLE)?;
                    self.wait(&mut poll, uuid, |events| {
                        events.iter().any(|event| {
                            event.token() == PEER && (event.is_read_closed() || event.is_error())
                        }) || match socket.peek(&mut [0]) {
                            Ok(size) => size == 0,
                            Err(error) => !matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ),
                        }
                    })
                })();
                restore.set_nonblocking(false)?;
                result
            }
            Socket::Memory(pipe) => {
                let weak = Arc::downgrade(&wake);
                pipe.on_ready(move || {
                    if let Some(wake) = weak.upgrade() {
                        let _ = wake.wake();
                    }
                });
                self.wait(&mut poll, uuid, |_| reader.peer_closed())
            }
        };
        self.shared
            .admission
            .lock()
            .unwrap()
            .waiters
            .remove(&self.conn);
        result
    }

    fn wait(
        &self,
        poll: &mut mio::Poll,
        uuid: u128,
        peer_closed: impl Fn(&mio::Events) -> bool,
    ) -> io::Result<LoginWait> {
        let deadline = Instant::now() + SLOW_LOGIN;
        let mut events = mio::Events::with_capacity(2);
        loop {
            if peer_closed(&events) {
                return Ok(LoginWait::Gone);
            }
            {
                let mut state = self.shared.admission.lock().unwrap();
                if self.shared.is_stopping() {
                    return Ok(LoginWait::Refused(translatable(SHUTDOWN, &[])));
                }
                let Some(pending) = state.pending.get(&self.conn) else {
                    return Ok(LoginWait::Refused(translatable(DUPLICATE_LOGIN, &[])));
                };
                if pending.uuid != uuid
                    || pending.generation != self.generation
                    || pending.superseded
                {
                    return Ok(LoginWait::Refused(translatable(DUPLICATE_LOGIN, &[])));
                }
                if !state.uuid_blocked(uuid) {
                    if let Some(pending) = state.pending.get_mut(&self.conn) {
                        pending.phase = PendingPhase::Configuring;
                    }
                    return Ok(LoginWait::Ready);
                }
            }
            let time = deadline.saturating_duration_since(Instant::now());
            if time.is_zero() {
                return Ok(LoginWait::Refused(translatable(
                    "multiplayer.disconnect.slow_login",
                    &[],
                )));
            }
            match poll.poll(&mut events, Some(time)) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::{Lan, NetConfig, data::SyncData};
    use std::{
        sync::{Barrier, Mutex, atomic::AtomicU32, mpsc},
        thread,
        time::Duration,
    };
    use sunrise_protocol::connection::{Connection, Pipe};

    const UUID: u128 = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
    const ADDRESS: &str = "127.0.0.1:25565";

    fn lan(max_players: usize) -> Lan {
        let config = NetConfig {
            announce: false,
            listen: false,
            ..NetConfig::loopback(0, "Admission".into(), max_players)
        };
        Lan::start_with(Arc::new(SyncData::empty()), config).unwrap()
    }

    fn wait_until(mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "condition was not met in time");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn assert_unique_placed(shared: &Shared) {
        let state = shared.admission.lock().unwrap();
        let mut uuids: Vec<u128> = state.placed.iter().map(|p| p.uuid).collect();
        uuids.sort_unstable();
        let before = uuids.len();
        uuids.dedup();
        assert_eq!(
            before,
            uuids.len(),
            "duplicate placed UUID: {:?}",
            state
                .placed
                .iter()
                .map(|p| (p.conn, p.uuid, p.generation))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn rapid_switch_waits_for_old_and_stale_cleanup_keeps_new() {
        let lan = lan(8);
        let shared = lan.shared.clone();
        let address: SocketAddr = ADDRESS.parse().unwrap();
        let (old_attempt, victims) = shared.verify_login(1, address, UUID, "Old").unwrap();
        assert!(victims.is_empty());
        assert!(shared.place_player(1, UUID, "Old".into()));

        let (new_attempt, victims) = shared.verify_login(2, address, UUID, "New").unwrap();
        assert_eq!(victims, vec![1]);
        let (tx, rx) = mpsc::channel();
        let shared_for_thread = shared.clone();
        let handle = thread::spawn(move || {
            let (_keep, server) = Pipe::pair();
            let connection = Connection::local(server);
            let wait = new_attempt
                .wait_for_leave(UUID, victims, &connection.reader)
                .unwrap();
            tx.send((new_attempt, wait)).unwrap();
            drop(shared_for_thread);
        });
        wait_until(|| shared.admission.lock().unwrap().waiters.contains_key(&2));
        shared.finish_leave(1);
        let (new_attempt, wait) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        handle.join().unwrap();
        assert!(matches!(wait, LoginWait::Ready));
        assert!(shared.place_player(2, UUID, "New".into()));
        assert_eq!(shared.online_profiles(), vec![(UUID, "New".to_owned())]);

        // Delayed cleanup of the evicted old session must not touch the new one.
        shared.finish_leave(1);
        drop(old_attempt);
        assert_eq!(shared.online_profiles(), vec![(UUID, "New".to_owned())]);

        shared.finish_leave(2);
        drop(new_attempt);
        assert!(shared.online_profiles().is_empty());
    }

    #[test]
    fn superseded_configuring_and_held_sessions_cannot_place() {
        let lan = lan(8);
        let shared = lan.shared.clone();
        let address: SocketAddr = ADDRESS.parse().unwrap();

        let (old_configuring, victims) = shared.verify_login(1, address, UUID, "Old").unwrap();
        assert!(victims.is_empty());
        let (new_configuring, victims) = shared.verify_login(2, address, UUID, "New").unwrap();
        assert!(victims.is_empty());
        drop(old_configuring);
        assert!(
            shared
                .configuration_refusal(2, address, UUID, "New")
                .is_none()
        );
        assert!(shared.place_player(2, UUID, "New".into()));
        shared.finish_leave(2);
        drop(new_configuring);

        let (held_attempt, victims) = shared.verify_login(3, address, UUID, "Held").unwrap();
        assert!(victims.is_empty());
        assert!(shared.hold_player(3));
        let (replacement, victims) = shared
            .verify_login(4, address, UUID, "Replacement")
            .unwrap();
        assert_eq!(victims, vec![3]);
        // The evicted held session cannot be placed after it was superseded.
        assert!(!shared.place_player(3, UUID, "Held".into()));
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let (_keep, server) = Pipe::pair();
            let connection = Connection::local(server);
            let wait = replacement
                .wait_for_leave(UUID, victims, &connection.reader)
                .unwrap();
            tx.send((replacement, wait)).unwrap();
        });
        wait_until(|| shared.admission.lock().unwrap().waiters.contains_key(&4));
        shared.finish_leave(3);
        let (replacement, wait) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        handle.join().unwrap();
        assert!(matches!(wait, LoginWait::Ready));
        assert!(shared.place_player(4, UUID, "Replacement".into()));
        assert_eq!(
            shared.online_profiles(),
            vec![(UUID, "Replacement".to_owned())]
        );
        shared.finish_leave(3);
        drop(held_attempt);
        drop(replacement);
        assert_eq!(
            shared.online_profiles(),
            vec![(UUID, "Replacement".to_owned())]
        );
    }

    #[test]
    fn concurrent_rapid_switches_never_place_two_sessions_with_one_uuid() {
        let lan = lan(64);
        let shared = lan.shared.clone();
        let threads = 8;
        let iterations = 60;
        let barrier = Arc::new(Barrier::new(threads));
        let old_conns = Arc::new(Mutex::new(Vec::<u32>::new()));
        let names = Arc::new(AtomicU32::new(0));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let shared = shared.clone();
                let barrier = barrier.clone();
                let old_conns = old_conns.clone();
                let names = names.clone();
                thread::spawn(move || {
                    barrier.wait();
                    for iteration in 0..iterations {
                        let conn = shared.next_id().unwrap();
                        let name = format!("P{}", names.fetch_add(1, Ordering::Relaxed));
                        let address: SocketAddr = ADDRESS.parse().unwrap();
                        let Ok((attempt, victims)) =
                            shared.verify_login(conn, address, UUID, &name)
                        else {
                            continue;
                        };
                        assert_unique_placed(&shared);
                        let held = (iteration + conn as usize).is_multiple_of(3);
                        if held {
                            let _ = shared.hold_player(conn);
                        }
                        if victims.is_empty() && (iteration + conn as usize).is_multiple_of(2) {
                            let _ = shared.place_player(conn, UUID, name.clone());
                        } else if !victims.is_empty() {
                            for victim in victims {
                                shared.finish_leave(victim);
                            }
                        }
                        assert_unique_placed(&shared);
                        if (iteration + conn as usize).is_multiple_of(5) {
                            shared.finish_leave(conn);
                        }
                        if let Some(old) = old_conns.lock().unwrap().get(conn as usize % 3).copied()
                        {
                            shared.finish_leave(old);
                        }
                        if old_conns.lock().unwrap().len() < 8 {
                            old_conns.lock().unwrap().push(conn);
                        }
                        if (iteration + conn as usize).is_multiple_of(4) {
                            let _ = shared.configuration_refusal(conn, address, UUID, &name);
                        }
                        drop(attempt);
                        assert_unique_placed(&shared);
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_unique_placed(&shared);
        let mut left: Vec<u32> = {
            let state = shared.admission.lock().unwrap();
            state
                .pending
                .keys()
                .chain(state.placed.iter().map(|p| &p.conn))
                .copied()
                .collect()
        };
        left.sort_unstable();
        left.dedup();
        for conn in left {
            shared.finish_leave(conn);
        }
        assert!(shared.online_profiles().is_empty());
    }
}
