//! Room key agreement: a sans-IO state machine tying signed announcements, TOFU trust,
//! pairwise Noise channels and sender keys together (spec section 6.3).
//!
//! The server is treated as hostile. Invariants:
//! - my sender key leaves only over a ready pairwise channel, to a current member whose latest
//!   announce verified and whose trust is not `KeyChanged`;
//! - an identity never receives a key of mine that sealed audio before its link opened
//!   (`Peer::min_epoch`, enforced in `open_link`), so it cannot open earlier frames;
//! - a member's sender keys are accepted only from that member's own channel;
//! - every join/leave rotates my key; the sealer switches 500 ms later so peers have the new
//!   key before frames use it;
//! - chat uses the same keys: it is sealed with exactly the key audio is sealed with, and a
//!   member's chat opener receives exactly the keys its link's audio opener receives (it may
//!   hold up to two older keys of the same identity across link rebuilds), so the rules above
//!   hold for chat too; chat replay state is kept per key for the whole client run (the
//!   session lends it to each `E2e` and takes it back), so rebuilt links, recreated members,
//!   swapped identities, re-entered rooms and reconnects cannot reset it;
//! - announces are signed for, and accepted only for, this room.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use protocol::{ClientMsg, MemberId, MemberInfo, RoomId};

use super::announce::{sign_announce, verify_announce, AnnounceError};
use super::audio::{AudioOpener, AudioSealer, SenderKey};
use super::chat::{ChatError, ChatOpener, ChatReplay, ChatSealer};
use super::identity::{Identity, IdentityPublic};
use super::pair::{Inner, PairChannel, PairError, VoiceState};
use super::trust::{safety_code, KnownDevices, Trust};

/// Delay between generating a new sender key and sealing with it.
const SWITCH_DELAY: Duration = Duration::from_millis(500);
/// Minimum spacing of `Hello1`s to one member (restarts and retries), so a hostile server
/// cannot make us loop at full speed.
const HELLO_INTERVAL: Duration = Duration::from_secs(1);
/// Cap of the exponential backoff (1, 2, 4, 8 s) between `Hello1` re-sends while a link is
/// not ready, so a relay round trip above `HELLO_INTERVAL` still lets an answer land.
const MAX_HELLO_INTERVAL: Duration = Duration::from_secs(8);
/// A coalesced rotation may postpone the switch at most this long past its first deadline, so
/// continuous churn cannot keep the sealer on a key that departed members hold.
const MAX_DEFER: Duration = Duration::from_secs(1);
/// Re-announce period: keeps the server's cached announce (replayed to newcomers) far from
/// `ANNOUNCE_MAX_SKEW_MS`.
const REANNOUNCE: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum E2eEvent {
    Member { id: MemberId, name: String, identity: IdentityPublic, trust: Trust, code: String },
    Rejected { id: MemberId, reason: AnnounceError },
    /// What a member has muted changed; until the first one, nothing.
    Voice { id: MemberId, state: VoiceState },
}

#[derive(Debug, Default)]
pub struct Output {
    pub send: Vec<ClientMsg>,
    pub events: Vec<E2eEvent>,
    /// Test log of sender keys sent: (recipient, epoch).
    #[cfg(test)]
    pub keys_sent: Vec<(MemberId, u16)>,
}

struct Pending {
    key: SenderKey,
    /// Deadline set by the first change of this rotation; coalescing never defers past
    /// `first_due + MAX_DEFER`.
    first_due: Instant,
    switch_at: Instant,
}

struct Peer {
    name: String,
    /// Oldest epoch of my sender keys this member may receive.
    min_epoch: u16,
    /// Identity from the member's latest announce, if it verified.
    identity: Option<IdentityPublic>,
    /// Present only while the member is eligible (verified, not `KeyChanged`).
    link: Option<Link>,
    /// Chat keys of the verified identity (its `owner`), fed only from this member's own
    /// channel, beside `Link::opener`. A different identity starts from a new opener, so its
    /// keys are not shadowed by another device's key of the same epoch. Replay state lives in
    /// `E2e::chat_replay`, so neither a rebuilt link nor a recreated peer resets it.
    chat: Option<ChatOpener>,
    /// As last reported to the caller for this identity.
    voice: VoiceState,
}

struct Link {
    channel: PairChannel,
    /// Holds only keys received over `channel`.
    opener: AudioOpener,
    initiator: bool,
    last_hello: Option<Instant>,
    /// Minimum spacing before the next `Hello1`: `HELLO_INTERVAL`, doubled on each re-send
    /// while not ready (up to `MAX_HELLO_INTERVAL`), reset when the handshake completes.
    hello_interval: Duration,
    /// Initiator only: a `Hello1` is owed but was rate-limited.
    restart_due: bool,
}

pub struct E2e {
    identity: Arc<Identity>,
    my_public: IdentityPublic,
    trust: Arc<Mutex<KnownDevices>>,
    me: MemberId,
    my_name: String,
    room: RoomId,
    peers: HashMap<MemberId, Peer>,
    current: SenderKey,
    sealer: AudioSealer,
    /// Always built from the same key as `sealer`.
    chat: ChatSealer,
    /// Highest opened chat counter per sender key, for every member; lent by the caller for
    /// the whole client run and returned by `into_chat_replay`.
    chat_replay: ChatReplay,
    pending: Option<Pending>,
    /// Latest time seen from the caller, for `trust_changed` (which takes none).
    clock: Instant,
    /// `(instant, unix ms)` at construction, to derive wall-clock time for re-announces.
    base: (Instant, u64),
    last_announce: Instant,
    /// What I have muted, as the others should see it.
    voice: VoiceState,
}

/// `e` is `min` or newer in wrapping u16 epoch order.
fn at_least(e: u16, min: u16) -> bool {
    (e.wrapping_sub(min) as i16) >= 0
}

fn relay(out: &mut Output, to: MemberId, blob: Vec<u8>) {
    out.send.push(ClientMsg::Relay { to, blob });
}

fn send_key(out: &mut Output, to: MemberId, link: &mut Link, min_epoch: u16, key: &SenderKey) {
    if !link.channel.is_ready() || !at_least(key.epoch, min_epoch) {
        return;
    }
    if let Ok(blob) = link.channel.send(&Inner::SenderKey { epoch: key.epoch, key: *key.secret() }) {
        relay(out, to, blob);
        #[cfg(test)]
        out.keys_sent.push((to, key.epoch));
    }
}

fn send_voice(out: &mut Output, to: MemberId, link: &mut Link, state: VoiceState) {
    if !link.channel.is_ready() {
        return;
    }
    if let Ok(blob) = link.channel.send(&Inner::Voice(state)) {
        relay(out, to, blob);
    }
}

/// Initiator: sends a fresh `Hello1` unless one went out less than `hello_interval` ago, in
/// which case it is remembered and sent from `tick`. A re-send on a link that is still not
/// ready doubles the interval (backoff), so slow relays are not flooded with restarts.
fn hello(out: &mut Output, to: MemberId, link: &mut Link, now: Instant) {
    if !link.initiator {
        return;
    }
    if link.last_hello.is_some_and(|t| now.saturating_duration_since(t) < link.hello_interval) {
        link.restart_due = true;
        return;
    }
    if link.last_hello.is_some() && !link.channel.is_ready() {
        link.hello_interval = (link.hello_interval * 2).min(MAX_HELLO_INTERVAL);
    }
    link.last_hello = Some(now);
    link.restart_due = false;
    if let Some(h1) = link.channel.start() {
        relay(out, to, h1);
    }
}

impl Peer {
    fn new(name: String, min_epoch: u16) -> Self {
        Self { name, min_epoch, identity: None, link: None, chat: None, voice: VoiceState::default() }
    }
}

impl E2e {
    /// Joins `room`: `members` as listed by the server's `Welcome` (I may be included). The
    /// returned `Output` carries my signed announce; my first sender key has epoch `next_epoch`.
    /// `chat_replay` is the replay log of every earlier `E2e` of this run: a fresh one would let
    /// the server replay chat sealed under keys peers re-send to the new state.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        identity: Arc<Identity>,
        trust: Arc<Mutex<KnownDevices>>,
        me: MemberId,
        my_name: String,
        room: RoomId,
        members: &[MemberInfo],
        next_epoch: u16,
        chat_replay: ChatReplay,
        now: Instant,
        now_ms: u64,
    ) -> (Self, Output) {
        let current = SenderKey::generate(next_epoch);
        let peers = members
            .iter()
            .filter(|m| m.id != me)
            .map(|m| {
                let peer = Peer::new(m.name.clone(), next_epoch);
                (m.id, peer)
            })
            .collect();
        let out = Output {
            send: vec![ClientMsg::Announce { blob: sign_announce(&identity, &my_name, room, now_ms) }],
            ..Output::default()
        };
        let e2e = Self {
            my_public: identity.public(),
            identity,
            trust,
            me,
            my_name,
            room,
            peers,
            sealer: AudioSealer::new(me, &current),
            chat: ChatSealer::new(&current),
            chat_replay,
            current,
            pending: None,
            clock: now,
            base: (now, now_ms),
            last_announce: now,
            voice: VoiceState::default(),
        };
        (e2e, out)
    }

    fn observe(&mut self, now: Instant) {
        self.clock = self.clock.max(now);
    }

    /// Broadcasts a freshly signed announce (wall clock derived from the construction base).
    fn announce_self(&mut self, now: Instant, out: &mut Output) {
        let (base, base_ms) = self.base;
        let now_ms = base_ms.saturating_add(now.saturating_duration_since(base).as_millis() as u64);
        let blob = sign_announce(&self.identity, &self.my_name, self.room, now_ms);
        out.send.push(ClientMsg::Announce { blob });
        self.last_announce = now;
    }

    fn trust_store(&self) -> MutexGuard<'_, KnownDevices> {
        self.trust.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Epoch of my newest sender key (pending or current).
    fn newest_epoch(&self) -> u16 {
        self.pending.as_ref().map_or(self.current.epoch, |p| p.key.epoch)
    }

    /// Generates a fresh pending key one epoch past the newest, (re)starts the switch timer and
    /// sends the key to every ready, eligible channel. A previous pending key is discarded unused.
    fn rotate(&mut self, now: Instant, out: &mut Output) {
        let key = SenderKey::generate(self.newest_epoch().wrapping_add(1));
        for (&id, peer) in &mut self.peers {
            if let Some(link) = peer.link.as_mut() {
                send_key(out, id, link, peer.min_epoch, &key);
            }
        }
        let fresh = now + SWITCH_DELAY;
        let (first_due, switch_at) = match &self.pending {
            Some(p) => (p.first_due, fresh.min(p.first_due + MAX_DEFER)),
            None => (fresh, fresh),
        };
        self.pending = Some(Pending { key, first_due, switch_at });
    }

    /// Rotates and raises `id`'s floor to the new key: called when an identity that may hold my
    /// keys stops being the one I talk to, so whoever comes next gets only keys made after.
    fn reset_floor(&mut self, id: MemberId, now: Instant, out: &mut Output) {
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.link = None;
        }
        self.rotate(now, out);
        let newest = self.newest_epoch();
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.min_epoch = newest;
        }
    }

    fn member_event(&self, id: MemberId, trust: Trust) -> Option<E2eEvent> {
        let peer = self.peers.get(&id)?;
        let identity = peer.identity.as_ref()?;
        Some(E2eEvent::Member {
            id,
            name: peer.name.clone(),
            identity: *identity,
            trust,
            code: safety_code(&self.my_public, identity),
        })
    }

    /// Creates the pairwise channel to an eligible member; the initiator sends `Hello1`.
    ///
    /// Invariant: an identity never receives a key that sealed audio before its link opened.
    /// If the member's floor is a key I already seal with (or an older one), rotate first and
    /// raise the floor to the fresh, still unused key. A floor on the unused pending key (the
    /// usual join, then announce within 500 ms) needs nothing.
    fn open_link(&mut self, id: MemberId, now: Instant, out: &mut Output) {
        let Some(peer) = self.peers.get(&id) else { return };
        if peer.identity.is_none() {
            return;
        }
        if at_least(self.current.epoch, peer.min_epoch) {
            self.reset_floor(id, now, out);
        }
        let Some(peer) = self.peers.get_mut(&id) else { return };
        let Some(their) = peer.identity else { return };
        let mut link = Link {
            channel: PairChannel::new(&self.identity, &their),
            opener: AudioOpener::new(id),
            initiator: self.my_public.sign < their.sign,
            last_hello: None,
            hello_interval: HELLO_INTERVAL,
            restart_due: false,
        };
        hello(out, id, &mut link, now);
        peer.link = Some(link);
    }

    pub fn member_joined(&mut self, m: &MemberInfo, now: Instant) -> Output {
        self.observe(now);
        let mut out = Output::default();
        if m.id == self.me {
            return out;
        }
        // Rotate first: the newcomer's floor is the fresh key, never one it could have recorded.
        self.rotate(now, &mut out);
        self.peers.insert(m.id, Peer::new(m.name.clone(), self.newest_epoch()));
        // The server replays cached announces to the newcomer; make sure mine is fresh.
        self.announce_self(now, &mut out);
        out
    }

    pub fn member_left(&mut self, id: MemberId, now: Instant) -> Output {
        self.observe(now);
        let mut out = Output::default();
        if self.peers.remove(&id).is_some() {
            self.rotate(now, &mut out);
        }
        out
    }

    pub fn announce(&mut self, from: MemberId, blob: &[u8], now: Instant, now_ms: u64) -> Output {
        self.observe(now);
        let mut out = Output::default();
        let Some(peer) = self.peers.get(&from) else { return out };
        let verified = verify_announce(blob, &peer.name, self.room, now_ms).and_then(|a| {
            if a.identity.sign == self.my_public.sign {
                Err(AnnounceError::OwnIdentity)
            } else {
                Ok(a.identity)
            }
        });
        let identity = match verified {
            Ok(identity) => identity,
            Err(reason) => {
                let Some(peer) = self.peers.get_mut(&from) else { return out };
                peer.link = None;
                let had_identity = peer.identity.take().is_some();
                out.events.push(E2eEvent::Rejected { id: from, reason });
                if had_identity {
                    // It may hold my current key: keep future audio from it, and from whatever
                    // identity this member presents next.
                    self.reset_floor(from, now, &mut out);
                }
                return out;
            }
        };
        if peer.identity == Some(identity) {
            return out;
        }
        let changed = peer.identity.is_some();
        let name = peer.name.clone();
        let trust = self.trust_store().check(&name, &identity);
        if let Some(peer) = self.peers.get_mut(&from) {
            peer.identity = Some(identity);
            peer.link = None;
            peer.voice = VoiceState::default();
            if peer.chat.as_ref().map(ChatOpener::owner) != Some(&identity.sign) {
                peer.chat = Some(ChatOpener::new(&identity.sign));
            }
        }
        if changed {
            // A different device now speaks for this member: it gets only keys from now on.
            self.reset_floor(from, now, &mut out);
        }
        out.events.extend(self.member_event(from, trust));
        if trust != Trust::KeyChanged {
            self.open_link(from, now, &mut out);
        }
        out
    }

    pub fn relay(&mut self, from: MemberId, blob: &[u8], now: Instant) -> Output {
        self.observe(now);
        let mut out = Output::default();
        let Some(peer) = self.peers.get_mut(&from) else { return out };
        let min_epoch = peer.min_epoch;
        let Peer { link, chat, .. } = peer;
        let Some(link) = link.as_mut() else { return out };
        match link.channel.receive(blob) {
            Ok((reply, Some(Inner::SenderKey { epoch, key }))) => {
                if let Some(r) = reply {
                    relay(&mut out, from, r);
                }
                let key = SenderKey::from_parts(epoch, key);
                if let Some(chat) = chat {
                    chat.add_key(&key);
                }
                link.opener.add_key(key);
            }
            Ok((_, Some(Inner::Voice(state)))) => {
                if peer.voice != state {
                    peer.voice = state;
                    out.events.push(E2eEvent::Voice { id: from, state });
                }
            }
            Ok((reply, None)) => {
                // A handshake completed (a new session): (re)send my keys over it.
                if let Some(r) = reply {
                    relay(&mut out, from, r);
                }
                link.restart_due = false;
                link.hello_interval = HELLO_INTERVAL;
                send_key(&mut out, from, link, min_epoch, &self.current);
                if let Some(p) = &self.pending {
                    send_key(&mut out, from, link, min_epoch, &p.key);
                }
                send_voice(&mut out, from, link, self.voice);
            }
            // Junk or a replay says nothing about our session.
            Err(PairError::Malformed | PairError::Replay | PairError::Exhausted) => {}
            // The peer holds a session we cannot use (e.g. after a stale or replayed Hello1):
            // the initiator starts over (rate-limited). A responder waits for the next Hello1.
            Err(_) => hello(&mut out, from, link, now),
        }
        out
    }

    /// Tells the room what I have muted; whoever joins later learns it with my keys.
    pub fn set_voice(&mut self, state: VoiceState) -> Output {
        let mut out = Output::default();
        if self.voice == state {
            return out;
        }
        self.voice = state;
        for (&id, peer) in &mut self.peers {
            if let Some(link) = peer.link.as_mut() {
                send_voice(&mut out, id, link, state);
            }
        }
        out
    }

    /// Re-reads trust for `id` after `KnownDevices::accept`/`verify`.
    pub fn trust_changed(&mut self, id: MemberId) -> Output {
        let mut out = Output::default();
        let Some(peer) = self.peers.get(&id) else { return out };
        let Some(identity) = peer.identity else { return out };
        let name = peer.name.clone();
        let trust = self.trust_store().check(&name, &identity);
        out.events.extend(self.member_event(id, trust));
        let has_link = self.peers.get(&id).is_some_and(|p| p.link.is_some());
        if trust == Trust::KeyChanged {
            if has_link {
                self.reset_floor(id, self.clock, &mut out);
            }
        } else if !has_link {
            self.open_link(id, self.clock, &mut out);
        }
        out
    }

    pub fn tick(&mut self, now: Instant) -> Output {
        self.observe(now);
        let mut out = Output::default();
        if self.pending.as_ref().is_some_and(|p| now >= p.switch_at) {
            if let Some(p) = self.pending.take() {
                // Exactly one sealer per key: this key never had one.
                self.sealer = AudioSealer::new(self.me, &p.key);
                self.chat = ChatSealer::new(&p.key);
                self.current = p.key;
            }
        }
        if now.saturating_duration_since(self.last_announce) >= REANNOUNCE {
            self.announce_self(now, &mut out);
        }
        for (&id, peer) in &mut self.peers {
            if let Some(link) = peer.link.as_mut() {
                if link.initiator && (link.restart_due || !link.channel.is_ready()) {
                    hello(&mut out, id, link, now);
                }
            }
        }
        out
    }

    /// Seals with the current (switched) key; returns its epoch.
    pub fn seal(&mut self, seq: u32, opus: &[u8], out: &mut Vec<u8>) -> Option<u16> {
        self.sealer.seal(seq, opus, out)
    }

    pub fn open(
        &mut self,
        sender: MemberId,
        epoch: u16,
        seq: u32,
        ct: &[u8],
        now: Instant,
        out: &mut Vec<u8>,
    ) -> bool {
        match self.peers.get_mut(&sender).and_then(|p| p.link.as_mut()) {
            Some(link) => link.opener.open(epoch, seq, ct, now, out),
            None => false,
        }
    }

    /// Seals `text` with the current (switched) key, as a `ClientMsg::Chat` for my room.
    pub fn seal_chat(&mut self, text: &str) -> Option<ClientMsg> {
        let blob = self.chat.seal(self.room, self.me, text)?;
        Some(ClientMsg::Chat { blob })
    }

    pub fn open_chat(&mut self, from: MemberId, blob: &[u8]) -> Result<String, ChatError> {
        match self.peers.get_mut(&from) {
            Some(Peer { link: Some(_), chat: Some(chat), .. }) => {
                chat.open(self.room, from, blob, &mut self.chat_replay)
            }
            _ => Err(ChatError::NoKey),
        }
    }

    /// The name `id`'s announce verified against; `None` until one has. Chat that opened
    /// came from this name, whatever the server's lobby says now.
    pub fn peer_name(&self, id: MemberId) -> Option<&str> {
        self.peers.get(&id).filter(|p| p.identity.is_some()).map(|p| p.name.as_str())
    }

    /// Ends this room's state, handing the chat replay log back for the next `E2e`.
    pub fn into_chat_replay(self) -> ChatReplay {
        self.chat_replay
    }

    #[cfg(test)]
    fn current_key(&self) -> &SenderKey {
        &self.current
    }

    /// First epoch for the next connection, so keys never repeat an epoch across reconnects.
    pub fn next_epoch(&self) -> u16 {
        self.newest_epoch().wrapping_add(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, VecDeque};
    use std::time::Duration;

    use protocol::ServerMsg;

    use super::super::audio::TAG_LEN;

    const T0_MS: u64 = 1_800_000_000_000;

    struct Client {
        e2e: E2e,
        identity: Arc<Identity>,
        trust: Arc<Mutex<KnownDevices>>,
        _dir: Arc<tempfile::TempDir>,
        name: String,
        inbox: VecDeque<ServerMsg>,
        events: Vec<E2eEvent>,
        seq: u32,
    }

    struct Frame {
        epoch: u16,
        seq: u32,
        ct: Vec<u8>,
    }

    /// In-memory server: ordered per-recipient queues, stamps `from`, caches and broadcasts
    /// announces, delivers relays only to `to`.
    struct Net {
        room: RoomId,
        now: Instant,
        now_ms: u64,
        next_id: MemberId,
        clients: BTreeMap<MemberId, Client>,
        gone: BTreeMap<MemberId, Client>,
        announces: BTreeMap<MemberId, Vec<u8>>,
        relays: Vec<(MemberId, MemberId, Vec<u8>)>,
        /// (from, to, epoch) of every sender key sent.
        keys: Vec<(MemberId, MemberId, u16)>,
        /// One-way delay of relayed blobs (zero: delivered at once).
        relay_delay: Duration,
        /// Relays held back by `relay_delay`: (due, to, message), in send order.
        in_flight: Vec<(Instant, MemberId, ServerMsg)>,
    }

    fn store() -> (Arc<tempfile::TempDir>, Arc<Mutex<KnownDevices>>) {
        let dir = tempfile::tempdir().unwrap();
        let k = KnownDevices::load(&dir.path().join("known.toml")).unwrap();
        (Arc::new(dir), Arc::new(Mutex::new(k)))
    }

    impl Net {
        fn new() -> Self {
            Net {
                room: 1,
                now: Instant::now(),
                now_ms: T0_MS,
                next_id: 1,
                clients: BTreeMap::new(),
                gone: BTreeMap::new(),
                announces: BTreeMap::new(),
                relays: Vec::new(),
                keys: Vec::new(),
                relay_delay: Duration::ZERO,
                in_flight: Vec::new(),
            }
        }

        fn join(&mut self, name: &str) -> MemberId {
            let (dir, trust) = store();
            self.join_with(name, Arc::new(Identity::generate()), trust, dir, 0)
        }

        /// The departed client `old` comes back (same identity and trust store, new id).
        fn rejoin(&mut self, old: MemberId) -> MemberId {
            let c = self.gone.remove(&old).unwrap();
            let epoch = c.e2e.next_epoch();
            self.join_with(&c.name, c.identity, c.trust, c._dir, epoch)
        }

        fn join_with(
            &mut self,
            name: &str,
            identity: Arc<Identity>,
            trust: Arc<Mutex<KnownDevices>>,
            dir: Arc<tempfile::TempDir>,
            next_epoch: u16,
        ) -> MemberId {
            let id = self.next_id;
            self.next_id += 1;
            let info = MemberInfo { id, name: name.into(), room: Some(1) };
            let mut members = Vec::new();
            for (&cid, c) in self.clients.iter_mut() {
                c.inbox.push_back(ServerMsg::MemberJoined(info.clone()));
                members.push(MemberInfo { id: cid, name: c.name.clone(), room: Some(1) });
            }
            let (e2e, out) = E2e::new(
                identity.clone(),
                trust.clone(),
                id,
                name.into(),
                self.room,
                &members,
                next_epoch,
                ChatReplay::default(),
                self.now,
                self.now_ms,
            );
            let inbox = self
                .announces
                .iter()
                .map(|(&from, blob)| ServerMsg::Announce { from, blob: blob.clone() })
                .collect();
            let c = Client {
                e2e,
                identity,
                trust,
                _dir: dir,
                name: name.into(),
                inbox,
                events: Vec::new(),
                seq: 0,
            };
            self.clients.insert(id, c);
            self.route(id, out);
            id
        }

        /// The server hands member `id` (same id and name) to a brand-new device.
        fn hijack(&mut self, id: MemberId) {
            let old = self.clients.remove(&id).unwrap();
            self.announces.remove(&id);
            let members: Vec<_> = self
                .clients
                .iter()
                .map(|(&cid, c)| MemberInfo { id: cid, name: c.name.clone(), room: Some(1) })
                .collect();
            let (dir, trust) = store();
            let identity = Arc::new(Identity::generate());
            let (e2e, out) =
                E2e::new(
                identity.clone(),
                trust.clone(),
                id,
                old.name.clone(),
                self.room,
                &members,
                0,
                ChatReplay::default(),
                self.now,
                self.now_ms,
            );
            let inbox = self
                .announces
                .iter()
                .map(|(&from, blob)| ServerMsg::Announce { from, blob: blob.clone() })
                .collect();
            let name = old.name.clone();
            self.gone.insert(id, old);
            let c = Client { e2e, identity, trust, _dir: dir, name, inbox, events: Vec::new(), seq: 0 };
            self.clients.insert(id, c);
            self.route(id, out);
        }

        /// Client `id` rebuilds its E2e for the same room (same id, device and trust store), as
        /// the session does on a forced reconnect; other members notice nothing.
        fn rebuild(&mut self, id: MemberId) {
            let c = self.clients.remove(&id).unwrap();
            let members: Vec<_> = self
                .clients
                .iter()
                .map(|(&cid, c)| MemberInfo { id: cid, name: c.name.clone(), room: Some(1) })
                .collect();
            let next_epoch = c.e2e.next_epoch();
            let (e2e, out) = E2e::new(
                c.identity.clone(),
                c.trust.clone(),
                id,
                c.name.clone(),
                self.room,
                &members,
                next_epoch,
                c.e2e.into_chat_replay(),
                self.now,
                self.now_ms,
            );
            let inbox = self
                .announces
                .iter()
                .map(|(&from, blob)| ServerMsg::Announce { from, blob: blob.clone() })
                .collect();
            self.clients.insert(id, Client { e2e, inbox, ..c });
            self.route(id, out);
        }

        /// Puts the device parked in `gone` under `id` back in place of the current one.
        fn swap_device(&mut self, id: MemberId) {
            let parked = self.gone.remove(&id).unwrap();
            let current = self.clients.insert(id, parked).unwrap();
            self.gone.insert(id, current);
        }

        /// `(initiator, responder)` of the pair: only the initiator's new link sends `Hello1`, so a
        /// link rebuilt there re-pairs without the other side rotating its key.
        fn roles(&mut self, x: MemberId, y: MemberId) -> (MemberId, MemberId) {
            let (px, py) = (self.client(x).identity.public(), self.client(y).identity.public());
            if px.sign < py.sign { (x, y) } else { (y, x) }
        }

        fn leave(&mut self, id: MemberId) {
            let c = self.clients.remove(&id).unwrap();
            self.gone.insert(id, c);
            self.announces.remove(&id);
            for c in self.clients.values_mut() {
                c.inbox.push_back(ServerMsg::MemberLeft { id });
            }
        }

        fn route(&mut self, from: MemberId, out: Output) {
            self.keys.extend(out.keys_sent.iter().map(|&(to, e)| (from, to, e)));
            if let Some(c) = self.clients.get_mut(&from) {
                c.events.extend(out.events);
            }
            for msg in out.send {
                match msg {
                    ClientMsg::Announce { blob } => {
                        self.announces.insert(from, blob.clone());
                        for (_, c) in self.clients.iter_mut().filter(|(&id, _)| id != from) {
                            c.inbox.push_back(ServerMsg::Announce { from, blob: blob.clone() });
                        }
                    }
                    ClientMsg::Relay { to, blob } => {
                        self.relays.push((from, to, blob.clone()));
                        if !self.relay_delay.is_zero() {
                            self.in_flight.push((self.now + self.relay_delay, to, ServerMsg::Relay { from, blob }));
                        } else if let Some(c) = self.clients.get_mut(&to).filter(|_| to != from) {
                            c.inbox.push_back(ServerMsg::Relay { from, blob });
                        }
                    }
                    ClientMsg::Hello { .. }
                    | ClientMsg::JoinRoom { .. }
                    | ClientMsg::LeaveRoom
                    | ClientMsg::CreateRoom { .. }
                    | ClientMsg::DeleteRoom { .. }
                    | ClientMsg::Chat { .. } => {}
                }
            }
        }

        /// Takes every queued announce from `from` out of `to`'s inbox (the server holds them back).
        fn withhold(&mut self, to: MemberId, from: MemberId) -> Vec<ServerMsg> {
            let inbox = &mut self.clients.get_mut(&to).unwrap().inbox;
            let (held, kept): (Vec<_>, Vec<_>) = inbox
                .drain(..)
                .partition(|m| matches!(m, ServerMsg::Announce { from: f, .. } if *f == from));
            inbox.extend(kept);
            held
        }

        fn inject(&mut self, to: MemberId, msg: ServerMsg) {
            self.clients.get_mut(&to).unwrap().inbox.push_back(msg);
        }

        fn deliver(&mut self) {
            for _ in 0..100_000 {
                let Some((id, msg)) =
                    self.clients.iter_mut().find_map(|(&id, c)| c.inbox.pop_front().map(|m| (id, m)))
                else {
                    return;
                };
                let (now, now_ms) = (self.now, self.now_ms);
                let e = &mut self.clients.get_mut(&id).unwrap().e2e;
                let out = match msg {
                    ServerMsg::MemberJoined(m) => e.member_joined(&m, now),
                    ServerMsg::MemberLeft { id } => e.member_left(id, now),
                    ServerMsg::Announce { from, blob } => e.announce(from, &blob, now, now_ms),
                    ServerMsg::Relay { from, blob } => e.relay(from, &blob, now),
                    _ => Output::default(),
                };
                self.route(id, out);
            }
            panic!("messages did not settle");
        }

        /// Advances time by `ms`, ticks every client and delivers everything.
        fn tick(&mut self, ms: u64) {
            self.now += Duration::from_millis(ms);
            self.now_ms += ms;
            let now = self.now;
            let (due, later): (Vec<_>, Vec<_>) =
                std::mem::take(&mut self.in_flight).into_iter().partition(|(t, _, _)| *t <= now);
            self.in_flight = later;
            for (_, to, msg) in due {
                if let Some(c) = self.clients.get_mut(&to) {
                    c.inbox.push_back(msg);
                }
            }
            self.deliver();
            let ids: Vec<_> = self.clients.keys().copied().collect();
            for id in ids {
                let out = self.clients.get_mut(&id).unwrap().e2e.tick(self.now);
                self.route(id, out);
            }
            self.deliver();
        }

        fn call(&mut self, id: MemberId, f: impl FnOnce(&mut E2e, Instant, u64) -> Output) {
            let out = f(&mut self.clients.get_mut(&id).unwrap().e2e, self.now, self.now_ms);
            self.route(id, out);
        }

        fn client(&mut self, id: MemberId) -> &mut Client {
            self.clients.get_mut(&id).or_else(|| self.gone.get_mut(&id)).unwrap()
        }

        fn frame(&mut self, from: MemberId) -> Frame {
            let c = self.client(from);
            c.seq += 1;
            let mut ct = Vec::new();
            let epoch = c.e2e.seal(c.seq, b"opus", &mut ct).unwrap();
            Frame { epoch, seq: c.seq, ct }
        }

        fn opens(&mut self, who: MemberId, from: MemberId, f: &Frame) -> bool {
            let now = self.now;
            let mut pt = Vec::new();
            self.client(who).e2e.open(from, f.epoch, f.seq, &f.ct, now, &mut pt) && pt == b"opus"
        }

        /// Seals one frame from `from` and tries to open it at every other present client.
        fn speak(&mut self, from: MemberId) -> Vec<(MemberId, bool)> {
            let f = self.frame(from);
            let ids: Vec<_> = self.clients.keys().copied().filter(|&id| id != from).collect();
            ids.into_iter().map(|id| (id, self.opens(id, from, &f))).collect()
        }

        fn all_hear(&mut self) -> bool {
            let ids: Vec<_> = self.clients.keys().copied().collect();
            ids.into_iter().all(|id| self.speak(id).iter().all(|&(_, h)| h))
        }
    }

    fn room(names: &[&str]) -> (Net, Vec<MemberId>) {
        let mut net = Net::new();
        let ids = names
            .iter()
            .map(|n| {
                let id = net.join(n);
                net.deliver();
                id
            })
            .collect();
        net.tick(600);
        (net, ids)
    }

    #[test]
    fn slow_relay_still_pairs_without_hello_storm() {
        let mut net = Net::new();
        net.relay_delay = Duration::from_millis(1500); // round trip 3 s, above HELLO_INTERVAL
        let a = net.join("a");
        net.deliver();
        let b = net.join("b");
        net.deliver();
        for _ in 0..300 {
            net.tick(100);
        }
        assert!(net.all_hear(), "a pair with a 1.5 s relay delay becomes ready");
        let settled = net.relays.len();
        for _ in 0..300 {
            net.tick(100);
        }
        assert_eq!(net.relays.len(), settled, "no Hello1 retries once ready");
        let _ = (a, b);
    }

    #[test]
    fn three_members_hear_each_other() {
        let (mut net, ids) = room(&["a", "b", "c"]);
        assert!(net.all_hear());
        for &id in &ids {
            let members: Vec<_> = net
                .client(id)
                .events
                .iter()
                .filter_map(|e| match e {
                    E2eEvent::Member { id, trust: Trust::NewUser, .. } => Some(*id),
                    _ => None,
                })
                .collect();
            assert_eq!(members.len(), 2, "{id}: {:?}", net.client(id).events);
        }
    }

    #[test]
    fn member_event_carries_safety_code() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let (pa, pb) = (net.client(a).identity.public(), net.client(b).identity.public());
        let code = super::super::safety_code(&pa, &pb);
        assert!(net.client(a).events.contains(&E2eEvent::Member {
            id: b,
            name: "b".into(),
            identity: pb,
            trust: Trust::NewUser,
            code: code.clone(),
        }));
        assert!(net.client(b).events.iter().any(|e| matches!(e,
            E2eEvent::Member { id, code: c, .. } if *id == a && *c == code)));
    }

    #[test]
    fn newcomer_cannot_open_frames_from_before_join() {
        let (mut net, ids) = room(&["a", "b"]);
        let a = ids[0];
        let old = net.frame(a);
        let c = net.join("c");
        net.deliver();
        // Before the switch a still seals with the pre-join key: c must not hear it.
        let during = net.frame(a);
        assert!(!net.opens(c, a, &during));
        net.tick(600);
        assert!(!net.opens(c, a, &old));
        assert!(net.speak(a).iter().all(|&(_, h)| h));
    }

    #[test]
    fn leaver_cannot_open_frames_after_rotation() {
        let (mut net, ids) = room(&["a", "b", "c"]);
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        assert!(net.all_hear());
        let start = net.relays.len();
        net.leave(c);
        net.deliver();
        net.tick(600);
        assert!(!net.relays[start..].iter().any(|r| r.0 == a && r.1 == c));
        let f = net.frame(a);
        assert!(!net.opens(c, a, &f));
        assert!(net.opens(b, a, &f));
    }

    #[test]
    fn leaving_within_window_gets_no_newer_key() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let c = net.join("c");
        net.deliver();
        net.tick(100);
        assert!(net.keys.iter().any(|k| k.0 == a && k.1 == c), "c got the join key");
        let start = net.relays.len();
        net.leave(c);
        net.deliver();
        net.tick(600);
        assert!(!net.relays[start..].iter().any(|r| r.0 == a && r.1 == c));
        let f = net.frame(a);
        assert!(!net.opens(c, a, &f));
        assert!(net.opens(b, a, &f));
    }

    #[test]
    fn rejoin_within_window_cannot_open_earlier_frames() {
        let (mut net, ids) = room(&["a", "b", "c"]);
        let (a, c) = (ids[0], ids[2]);
        let old = net.frame(a);
        net.leave(c);
        net.deliver();
        net.tick(100);
        let before = net.frame(a);
        let c2 = net.rejoin(c);
        net.deliver();
        assert!(!net.opens(c2, a, &old));
        assert!(!net.opens(c2, a, &before));
        net.tick(600);
        assert!(!net.opens(c2, a, &before));
        assert!(net.all_hear());
    }

    #[test]
    fn junk_then_new_device_gets_no_old_key() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        assert!(net.all_hear());
        let old = net.frame(a);
        net.inject(a, ServerMsg::Announce { from: b, blob: vec![1, 2, 3] });
        net.deliver();
        let start = net.keys.len();
        net.hijack(b);
        net.deliver();
        net.tick(600);
        net.tick(1100);
        let to_b2: Vec<u16> =
            net.keys[start..].iter().filter(|k| k.0 == a && k.1 == b).map(|k| k.2).collect();
        assert!(!to_b2.is_empty(), "the new device is paired");
        assert!(to_b2.iter().all(|&e| at_least(e, old.epoch.wrapping_add(1))), "{to_b2:?} vs {}", old.epoch);
        assert!(!net.opens(b, a, &old));
    }

    #[test]
    fn junk_then_delayed_new_identity_gets_no_used_key() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        assert!(net.all_hear());
        net.inject(a, ServerMsg::Announce { from: b, blob: vec![1, 2, 3] });
        net.deliver();
        net.tick(600);
        let f = net.frame(a);
        let start = net.keys.len();
        net.hijack(b);
        net.deliver();
        net.tick(600);
        net.tick(1100);
        let to_b2: Vec<u16> =
            net.keys[start..].iter().filter(|k| k.0 == a && k.1 == b).map(|k| k.2).collect();
        assert!(!to_b2.is_empty(), "the new device is paired");
        assert!(to_b2.iter().all(|&e| at_least(e, f.epoch.wrapping_add(1))), "{to_b2:?} vs {}", f.epoch);
        assert!(!net.opens(b, a, &f));
    }

    #[test]
    fn delayed_announce_gets_no_used_key() {
        let (mut net, ids) = room(&["a", "b"]);
        let a = ids[0];
        let c = net.join("c");
        let held = net.withhold(a, c);
        assert!(!held.is_empty());
        net.deliver();
        net.tick(600);
        let f = net.frame(a);
        let start = net.keys.len();
        for m in held {
            net.inject(a, m);
        }
        net.deliver();
        net.tick(1100);
        assert!(!net.opens(c, a, &f));
        let to_c: Vec<u16> =
            net.keys[start..].iter().filter(|k| k.0 == a && k.1 == c).map(|k| k.2).collect();
        assert!(!to_c.is_empty());
        assert!(to_c.iter().all(|&e| at_least(e, f.epoch.wrapping_add(1))), "{to_c:?} vs {}", f.epoch);
        net.tick(600);
        assert!(!net.opens(c, a, &f));
        assert!(net.all_hear());
    }

    #[test]
    fn long_session_newcomer_accepts_members() {
        const HOUR: u64 = 3_600_000;
        // Joining re-announces: the newcomer sees fresh announces despite stale cached ones.
        let (mut net, _) = room(&["a", "b"]);
        net.now += Duration::from_millis(2 * HOUR);
        net.now_ms += 2 * HOUR;
        let _c = net.join("c");
        net.deliver();
        net.tick(600);
        assert!(net.all_hear());
        // Ticks re-announce periodically: the server's cache never goes stale.
        let (mut net, ids) = room(&["a", "b"]);
        for _ in 0..5 {
            net.tick(HOUR / 2);
        }
        for (&id, name) in ids.iter().zip(["a", "b"]) {
            assert!(verify_announce(&net.announces[&id], name, net.room, net.now_ms).is_ok());
        }
    }

    #[test]
    fn churn_does_not_starve_switch() {
        let (mut net, ids) = room(&["a", "b", "c"]);
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        let f0 = net.frame(a);
        assert!(net.opens(b, a, &f0));
        let e0 = f0.epoch;
        net.leave(c);
        net.deliver();
        let mut switched_at = None;
        for step in 1..=30u64 {
            if step % 4 == 0 {
                let msg = if step % 8 == 0 {
                    ServerMsg::MemberLeft { id: 90 }
                } else {
                    ServerMsg::MemberJoined(MemberInfo { id: 90, name: "x".into(), room: Some(1) })
                };
                net.inject(a, msg);
            }
            net.tick(100);
            let f = net.frame(a);
            if f.epoch != e0 && switched_at.is_none() {
                switched_at = Some(step * 100);
            }
            if switched_at.is_some() {
                assert!(!net.opens(c, a, &f), "leaver hears at {} ms", step * 100);
            }
            assert!(net.opens(b, a, &f), "gap at {} ms", step * 100);
        }
        assert!(switched_at.is_some_and(|t| t <= 1500), "switched at {switched_at:?}");
    }

    #[test]
    fn ghost_gets_no_key() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let ghost = 99;
        let b_blob = net.announces[&b].clone();
        net.inject(a, ServerMsg::MemberJoined(MemberInfo { id: ghost, name: "ghost".into(), room: Some(1) }));
        net.inject(a, ServerMsg::Announce { from: ghost, blob: b_blob });
        net.deliver();
        net.tick(600);
        net.tick(1100);
        assert!(net.client(a).events.contains(&E2eEvent::Rejected {
            id: ghost,
            reason: AnnounceError::NameMismatch
        }));
        assert!(!net.relays.iter().any(|(_, to, _)| *to == ghost));
        assert!(net.all_hear());
    }

    #[test]
    fn own_identity_is_never_paired() {
        let (mut net, ids) = room(&["a", "b"]);
        let a = ids[0];
        let twin = 98;
        let a_blob = net.announces[&a].clone();
        net.inject(a, ServerMsg::MemberJoined(MemberInfo { id: twin, name: "a".into(), room: Some(1) }));
        net.inject(a, ServerMsg::Announce { from: twin, blob: a_blob });
        net.deliver();
        net.tick(1100);
        assert!(net.client(a).events.contains(&E2eEvent::Rejected {
            id: twin,
            reason: AnnounceError::OwnIdentity
        }));
        assert!(!net.relays.iter().any(|(_, to, _)| *to == twin));
    }

    #[test]
    fn unknown_member_ignored() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let b_blob = net.announces[&b].clone();
        let (now, ms) = (net.now, net.now_ms);
        let e = &mut net.client(a).e2e;
        let out = e.announce(55, &b_blob, now, ms);
        assert!(out.send.is_empty() && out.events.is_empty());
        let out = e.relay(55, &[0, 1, 2], now);
        assert!(out.send.is_empty() && out.events.is_empty());
        let out = e.member_left(55, now);
        assert!(out.send.is_empty() && out.events.is_empty());
        assert!(!e.open(55, 0, 1, &[0; 40], now, &mut Vec::new()));
    }

    #[test]
    fn relay_from_wrong_member_ignored() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let c = 77;
        net.inject(a, ServerMsg::MemberJoined(MemberInfo { id: c, name: "c".into(), room: Some(1) }));
        net.deliver();
        let b_to_a: Vec<_> =
            net.relays.iter().filter(|r| r.0 == b && r.1 == a).map(|r| r.2.clone()).collect();
        assert!(!b_to_a.is_empty());
        let now = net.now;
        for blob in &b_to_a {
            let out = net.client(a).e2e.relay(c, blob, now);
            assert!(out.send.is_empty() && out.events.is_empty());
        }
        let f = net.frame(b);
        assert!(!net.opens(a, c, &f));
        // Also with a real channel to the impersonated member: b's blobs never install keys.
        let (mut net, ids) = room(&["a", "b", "c"]);
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        let b_to_a: Vec<_> =
            net.relays.iter().filter(|r| r.0 == b && r.1 == a).map(|r| r.2.clone()).collect();
        for blob in b_to_a {
            net.call(a, |e, now, _| e.relay(c, &blob, now));
        }
        net.deliver();
        net.tick(1100);
        assert!(net.all_hear());
        // a must not have filed b's key under c: a frame sealed as c with b's key fails.
        let b_key = net.client(b).e2e.current_key().clone();
        let now = net.now;
        let (mut ct, mut pt) = (Vec::new(), Vec::new());
        let e = AudioSealer::new(c, &b_key).seal(1000, b"opus", &mut ct).unwrap();
        assert!(!net.client(a).e2e.open(c, e, 1000, &ct, now, &mut pt));
        let e = AudioSealer::new(b, &b_key).seal(1000, b"opus", &mut ct).unwrap();
        assert!(net.client(a).e2e.open(b, e, 1000, &ct, now, &mut pt), "control: key is real");
    }

    fn same_device(old: &Identity) -> Identity {
        let mut bytes = Identity::generate().to_bytes();
        bytes[97..113].copy_from_slice(&old.public().device);
        Identity::from_bytes(&bytes).unwrap()
    }

    #[test]
    fn changed_key_gets_no_key_until_accepted() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        assert!(net.all_hear());
        net.leave(b);
        net.deliver();
        let old = net.gone.remove(&b).unwrap();
        let b2_id = Arc::new(same_device(&old.identity));
        let (dir, trust) = store();
        let start = net.relays.len();
        let b2 = net.join_with("b", b2_id.clone(), trust, dir, 0);
        net.deliver();
        net.tick(600);
        net.tick(1100);
        assert!(net.client(a).events.iter().any(|e| matches!(e,
            E2eEvent::Member { id, trust: Trust::KeyChanged, .. } if *id == b2)));
        assert!(!net.relays[start..].iter().any(|r| r.0 == a && r.1 == b2));
        assert!(net.speak(a).iter().all(|&(_, h)| !h));

        net.client(a).trust.lock().unwrap().accept("b", &b2_id.public());
        net.call(a, |e, _, _| e.trust_changed(b2));
        assert!(net.client(a).events.iter().any(|e| matches!(e,
            E2eEvent::Member { id, trust: Trust::Known, .. } if *id == b2)));
        net.deliver();
        net.tick(1100);
        net.tick(1100);
        assert!(net.all_hear());
    }

    #[test]
    fn rapid_churn_converges() {
        let (mut net, _) = room(&["a", "b"]);
        let c = net.join("c");
        net.deliver();
        net.tick(100);
        net.leave(c);
        net.deliver();
        net.tick(100);
        let _c2 = net.rejoin(c);
        net.deliver();
        net.tick(100);
        net.tick(600);
        assert!(net.all_hear());
    }

    #[test]
    fn no_audio_gap_during_rotation() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let _c = net.join("c");
        net.deliver();
        let mut epochs = Vec::new();
        for _ in 0..10 {
            let f = net.frame(a);
            epochs.push(f.epoch);
            assert!(net.opens(b, a, &f), "gap at epoch {}", f.epoch);
            net.tick(100);
        }
        assert_ne!(epochs.first(), epochs.last(), "the sealer switched keys");
    }

    #[test]
    fn rotation_coalesces_and_restarts_timer() {
        let (mut net, ids) = room(&["a"]);
        let a = ids[0];
        let start = net.client(a).e2e.next_epoch();
        let e0 = net.frame(a).epoch;
        net.call(a, |e, now, _| e.member_joined(&MemberInfo { id: 40, name: "x".into(), room: Some(1) }, now));
        net.tick(400);
        net.call(a, |e, now, _| e.member_left(40, now));
        net.tick(400);
        assert_eq!(net.frame(a).epoch, e0, "timer restarted by the second change");
        net.tick(200);
        assert_eq!(net.frame(a).epoch, e0.wrapping_add(2));
        assert_eq!(net.client(a).e2e.next_epoch(), start.wrapping_add(2));
    }

    #[test]
    fn epochs_wrap() {
        let (dir, trust) = store();
        let _d = dir;
        let now = Instant::now();
        let (mut e, out) =
            E2e::new(
            Arc::new(Identity::generate()),
            trust,
            1,
            "a".into(),
            1,
            &[],
            u16::MAX,
            ChatReplay::default(),
            now,
            T0_MS,
        );
        assert!(matches!(out.send[..], [ClientMsg::Announce { .. }]));
        assert_eq!(e.next_epoch(), 0);
        e.member_joined(&MemberInfo { id: 2, name: "b".into(), room: Some(1) }, now);
        e.tick(now + Duration::from_millis(600));
        assert_eq!(e.seal(1, b"x", &mut Vec::new()), Some(0));
        assert_eq!(e.next_epoch(), 1);
    }

    #[test]
    fn replayed_hello1_recovers() {
        let (mut net, ids) = room(&["a", "b", "c"]);
        let (x, y) = (ids[0], ids[1]);
        let (px, py) = (net.client(x).identity.public(), net.client(y).identity.public());
        let (i, r) = if px.sign < py.sign { (x, y) } else { (y, x) };
        let hello1 = net.relays.iter().find(|m| m.0 == i && m.1 == r).unwrap().2.clone();
        net.tick(1100);
        net.inject(r, ServerMsg::Relay { from: i, blob: hello1 });
        net.deliver();
        net.leave(ids[2]);
        net.deliver();
        net.tick(600);
        net.tick(1100);
        let f = net.frame(i);
        assert!(net.opens(r, i, &f), "responder hears initiator");
        let f = net.frame(r);
        assert!(net.opens(i, r, &f), "initiator hears responder");
    }

    #[test]
    fn hostile_input_never_panics() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let junk: [&[u8]; 6] = [&[], &[0], &[1, 200], &[2, 9, 9, 9], &[0xff; 64], &[0; 2000]];
        for blob in junk {
            net.call(a, |e, now, ms| e.announce(b, blob, now, ms));
            net.call(a, |e, now, _| e.relay(b, blob, now));
            let now = net.now;
            assert!(!net.client(a).e2e.open(b, 0, 0, blob, now, &mut Vec::new()));
        }
        net.call(a, |e, now, _| e.member_left(a, now));
        net.call(a, |e, now, _| e.member_joined(&MemberInfo { id: a, name: "a".into(), room: Some(1) }, now));
        net.deliver();
        net.tick(1100);
    }

    fn chat(net: &mut Net, from: MemberId, text: &str) -> Vec<u8> {
        match net.client(from).e2e.seal_chat(text) {
            Some(ClientMsg::Chat { blob }) => blob,
            other => panic!("expected a chat message, got {other:?}"),
        }
    }

    fn read(net: &mut Net, who: MemberId, from: MemberId, blob: &[u8]) -> Result<String, ChatError> {
        net.client(who).e2e.open_chat(from, blob)
    }

    #[test]
    fn chat_roundtrip_between_members() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let blob = chat(&mut net, a, "192.168.1.10:27015");
        assert_eq!(read(&mut net, b, a, &blob).as_deref(), Ok("192.168.1.10:27015"));
        assert_eq!(read(&mut net, b, b, &blob), Err(ChatError::NoKey), "no link to myself");
        assert_eq!(read(&mut net, b, 55, &blob), Err(ChatError::NoKey));
    }

    #[test]
    fn chat_sender_name_is_the_verified_one() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        assert_eq!(net.client(b).e2e.peer_name(a), Some("a"));
        assert_eq!(net.client(b).e2e.peer_name(55), None);
        // Once its announce fails, no name is vouched for.
        net.inject(b, ServerMsg::Announce { from: a, blob: vec![1, 2, 3] });
        net.deliver();
        assert_eq!(net.client(b).e2e.peer_name(a), None);
    }

    #[test]
    fn chat_replay_is_rejected() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let blob = chat(&mut net, a, "gg");
        assert!(read(&mut net, b, a, &blob).is_ok());
        assert_eq!(read(&mut net, b, a, &blob), Err(ChatError::Replay));
    }

    #[test]
    fn tampered_chat_fails() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let mut blob = chat(&mut net, a, "192.168.1.10:27015");
        let i = blob.len() - TAG_LEN - 1;
        blob[i] ^= 1;
        assert_eq!(read(&mut net, b, a, &blob), Err(ChatError::BadTag));
    }

    #[test]
    fn chat_is_bound_to_sender() {
        let (mut net, ids) = room(&["a", "b", "c"]);
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        let blob = chat(&mut net, a, "hej");
        assert!(read(&mut net, c, b, &blob).is_err(), "the server cannot re-attribute a message");
        assert_eq!(read(&mut net, c, a, &blob).as_deref(), Ok("hej"));
    }

    #[test]
    fn newcomer_cannot_read_older_chat() {
        let (mut net, ids) = room(&["a", "b"]);
        let a = ids[0];
        let old = chat(&mut net, a, "przed");
        let c = net.join("c");
        net.deliver();
        // Within the switch window a still seals with the pre-join key.
        let during = chat(&mut net, a, "w trakcie");
        net.tick(600);
        for blob in [&old, &during] {
            assert!(
                matches!(read(&mut net, c, a, blob), Err(ChatError::UnknownEpoch | ChatError::NoKey)),
                "newcomer read an older message"
            );
        }
        let after = chat(&mut net, a, "po");
        assert_eq!(read(&mut net, c, a, &after).as_deref(), Ok("po"));
    }

    #[test]
    fn chat_after_rotation_still_opens_previous_epoch() {
        let (mut net, ids) = room(&["a", "b", "c"]);
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        let old = chat(&mut net, a, "stary");
        net.leave(c);
        net.deliver();
        net.tick(600);
        let new = chat(&mut net, a, "nowy");
        assert_ne!(new, old);
        assert_eq!(read(&mut net, b, a, &new).as_deref(), Ok("nowy"));
        assert_eq!(read(&mut net, b, a, &old).as_deref(), Ok("stary"));
        assert!(read(&mut net, c, a, &new).is_err(), "the leaver cannot read new messages");
    }

    #[test]
    fn chat_sealer_follows_audio_key() {
        let (mut net, ids) = room(&["a", "b"]);
        let a = ids[0];
        let _c = net.join("c");
        net.deliver();
        net.tick(600);
        let epoch = net.frame(a).epoch;
        let blob = chat(&mut net, a, "x");
        assert_eq!(super::super::chat::blob_epoch(&blob), Some(epoch));
    }

    #[test]
    fn announce_for_other_room_is_rejected() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let b_identity = net.client(b).identity.clone();
        let foreign = sign_announce(&b_identity, "b", 2, net.now_ms);
        net.inject(a, ServerMsg::Announce { from: b, blob: foreign });
        net.deliver();
        assert!(net.client(a).events.contains(&E2eEvent::Rejected { id: b, reason: AnnounceError::WrongRoom }));
        assert!(verify_announce(&net.announces[&a], "a", net.room, net.now_ms).is_ok());
        assert_eq!(
            verify_announce(&net.announces[&a], "a", 2, net.now_ms),
            Err(AnnounceError::WrongRoom)
        );
    }

    #[test]
    fn chat_replay_survives_link_rebuild() {
        let (mut net, ids) = room(&["a", "b"]);
        let (b, a) = net.roles(ids[0], ids[1]);
        let old = chat(&mut net, a, "stary");
        assert!(read(&mut net, b, a, &old).is_ok());
        // The server breaks b's link to a with junk, then restores it with a's genuine announce.
        net.inject(b, ServerMsg::Announce { from: a, blob: vec![1, 2, 3] });
        net.deliver();
        let genuine = net.announces[&a].clone();
        net.inject(b, ServerMsg::Announce { from: a, blob: genuine });
        net.deliver();
        net.tick(600);
        net.tick(1100);
        assert_eq!(read(&mut net, b, a, &old), Err(ChatError::Replay));
        let fresh = chat(&mut net, a, "nowy");
        assert_eq!(read(&mut net, b, a, &fresh).as_deref(), Ok("nowy"), "the link came back");
    }

    #[test]
    fn chat_replay_survives_my_e2e_rebuild() {
        let (mut net, ids) = room(&["a", "b"]);
        // b initiates, so its rebuilt links re-pair and a re-sends its current key.
        let (b, a) = net.roles(ids[0], ids[1]);
        let old = chat(&mut net, a, "stary");
        assert_eq!(read(&mut net, b, a, &old).as_deref(), Ok("stary"));
        net.rebuild(b);
        net.deliver();
        net.tick(600);
        net.tick(1100);
        assert_eq!(read(&mut net, b, a, &old), Err(ChatError::Replay));
        let fresh = chat(&mut net, a, "nowy");
        assert_eq!(read(&mut net, b, a, &fresh).as_deref(), Ok("nowy"), "the link came back");
    }

    #[test]
    fn new_identity_starts_with_fresh_chat_keys() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let old = chat(&mut net, b, "stare urządzenie");
        assert!(read(&mut net, a, b, &old).is_ok());
        net.hijack(b);
        net.deliver();
        net.tick(600);
        net.tick(1100);
        let new = chat(&mut net, b, "nowe urządzenie");
        assert_eq!(read(&mut net, a, b, &new).as_deref(), Ok("nowe urządzenie"));
        assert!(read(&mut net, a, b, &old).is_err(), "the old device's keys are gone");
    }

    #[test]
    fn chat_replay_survives_member_recreated() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = net.roles(ids[0], ids[1]);
        let old = chat(&mut net, b, "stary");
        assert!(read(&mut net, a, b, &old).is_ok());
        let b_ann = net.announces[&b].clone();
        // The server pretends b left and came back under the same id: a builds a fresh Peer.
        net.inject(a, ServerMsg::MemberLeft { id: b });
        let name = net.client(b).name.clone();
        net.inject(a, ServerMsg::MemberJoined(MemberInfo { id: b, name, room: Some(1) }));
        net.deliver();
        net.inject(a, ServerMsg::Announce { from: b, blob: b_ann });
        net.deliver();
        net.tick(600);
        net.tick(1100);
        assert_eq!(read(&mut net, a, b, &old), Err(ChatError::Replay));
        let fresh = chat(&mut net, b, "nowy");
        assert_eq!(read(&mut net, a, b, &fresh).as_deref(), Ok("nowy"), "the link came back");
    }

    #[test]
    fn chat_replay_survives_identity_flip() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = net.roles(ids[0], ids[1]);
        let old = chat(&mut net, b, "stary");
        assert!(read(&mut net, a, b, &old).is_ok());
        let b1_ann = net.announces[&b].clone();
        // X1 -> X2: the server hands b's id to its own device.
        net.hijack(b);
        net.deliver();
        net.tick(600);
        net.tick(1100);
        // X2 -> X1: the original device is back under the same id.
        net.swap_device(b);
        net.announces.insert(b, b1_ann.clone());
        net.inject(a, ServerMsg::Announce { from: b, blob: b1_ann });
        net.deliver();
        net.tick(600);
        net.tick(1100);
        assert_eq!(read(&mut net, a, b, &old), Err(ChatError::Replay));
        let fresh = chat(&mut net, b, "nowy");
        assert_eq!(read(&mut net, a, b, &fresh).as_deref(), Ok("nowy"), "X1 is paired again");
    }

    #[test]
    fn restarted_sender_with_new_key_is_not_replay() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        let old = chat(&mut net, b, "przed restartem");
        assert!(read(&mut net, a, b, &old).is_ok());
        // b restarts the app: same identity, epochs and counters start over with a fresh key.
        net.leave(b);
        net.deliver();
        let gone = net.gone.remove(&b).unwrap();
        let b2 = net.join_with("b", gone.identity, gone.trust, gone._dir, 0);
        net.deliver();
        net.tick(600);
        net.tick(1100);
        let new = chat(&mut net, b2, "po restarcie");
        assert_eq!(super::super::chat::blob_epoch(&new), super::super::chat::blob_epoch(&old));
        assert_eq!(read(&mut net, a, b2, &new).as_deref(), Ok("po restarcie"));
    }

    #[test]
    fn member_cannot_burn_anothers_replay_state() {
        let (mut net, ids) = room(&["a", "b", "m"]);
        let (a, b, m) = (ids[0], ids[1], ids[2]);
        let first = chat(&mut net, b, "pierwsza");
        assert!(read(&mut net, a, b, &first).is_ok());
        // m re-shares b's key with a over m's own channel, under an epoch new to m's opener,
        // and seals with the highest counter as itself.
        let b_key = net.client(b).e2e.current_key().clone();
        let epoch = net.client(m).e2e.next_epoch().wrapping_add(5);
        let stolen = SenderKey::from_parts(epoch, *b_key.secret());
        let blob = {
            let link = net.client(m).e2e.peers.get_mut(&a).unwrap().link.as_mut().unwrap();
            link.channel.send(&Inner::SenderKey { epoch, key: *stolen.secret() }).unwrap()
        };
        net.route(m, Output { send: vec![ClientMsg::Relay { to: a, blob }], ..Output::default() });
        net.deliver();
        let room_id = net.room;
        let forged = ChatSealer::new(&stolen).with_counter(u32::MAX).seal(room_id, m, "cisza").unwrap();
        assert_eq!(read(&mut net, a, m, &forged).as_deref(), Ok("cisza"), "the forged blob did open");
        let next = chat(&mut net, b, "druga");
        assert_eq!(read(&mut net, a, b, &next).as_deref(), Ok("druga"));
    }

    fn voices(net: &mut Net, who: MemberId) -> Vec<(MemberId, VoiceState)> {
        let mut out = Vec::new();
        net.client(who).events.retain(|e| match e {
            E2eEvent::Voice { id, state } => {
                out.push((*id, *state));
                false
            }
            _ => true,
        });
        out
    }

    const MUTED: VoiceState = VoiceState { muted: true, deafened: false };

    #[test]
    fn a_mute_reaches_everyone_in_the_room() {
        let (mut net, ids) = room(&["a", "b", "c"]);
        let (a, b, c) = (ids[0], ids[1], ids[2]);
        assert!(voices(&mut net, b).is_empty(), "nothing is muted at first");
        net.call(a, |e, _, _| e.set_voice(MUTED));
        net.deliver();
        assert_eq!(voices(&mut net, b), [(a, MUTED)]);
        assert_eq!(voices(&mut net, c), [(a, MUTED)]);
        net.call(a, |e, _, _| e.set_voice(VoiceState::default()));
        net.deliver();
        assert_eq!(voices(&mut net, b), [(a, VoiceState::default())]);
    }

    #[test]
    fn a_newcomer_learns_who_is_already_muted() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        net.call(a, |e, _, _| e.set_voice(MUTED));
        net.deliver();
        let c = net.join("c");
        net.deliver();
        assert_eq!(voices(&mut net, c), [(a, MUTED)], "and nothing about b, who is not");
        // Setting the same again tells nobody anything.
        voices(&mut net, b);
        let before = net.relays.len();
        net.call(a, |e, _, _| e.set_voice(MUTED));
        net.deliver();
        assert_eq!(net.relays.len(), before);
    }

    #[test]
    fn a_member_whose_key_changed_is_told_nothing() {
        let (mut net, ids) = room(&["a", "b"]);
        let (a, b) = (ids[0], ids[1]);
        net.client(a).e2e.peers.get_mut(&b).unwrap().link = None;
        let before = net.relays.len();
        net.call(a, |e, _, _| e.set_voice(MUTED));
        assert_eq!(net.relays.len(), before);
    }
}
