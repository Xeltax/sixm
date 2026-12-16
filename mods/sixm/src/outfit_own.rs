//! A script on this game putting clothes on its own player (`skin.outfit`).
//!
//! What a server dresses the player in stays on that server. Before the first
//! script dress the clothes the player had are read and kept (the *before*
//! look); when the resource that dressed them lets go (it stops, fails to
//! start, the connection ends) or the look ends (death, a model change), the
//! before look is put back and what was put on is taken off again. Nothing is
//! taken off before every one of the before items is on, so the player is
//! never left bare, and only items this module put on are ever taken off. A
//! before look without items (a borrowed model reads none) takes nothing off.
//!
//! The work is done one pass a second, through the one paced outfit queue as
//! `Script` entries (see `outfit_queue.rs`). The game is reached through
//! [`Game`], so every rule below is tested without it.

use std::time::{Duration, Instant};

use larp_mod_api::Guid;

use super::BASE_VARIANT;
use super::queue::EnqueueResult;

/// The most items (and colour keys) in a look: what a look sends today, so
/// nobody wears something others cannot see.
pub(crate) const MOST_ITEMS: usize = super::WIRE_ITEMS;
/// The most different items a session may put on. Each is checked, and taken
/// off again, when the clothes go back.
pub(super) const MOST_TOUCHED: usize = 256;
/// The least time between two different looks being taken.
const BETWEEN_LOOKS: Duration = Duration::from_millis(250);
/// A read of the player's clothes is kept this long.
const READ_KEPT: Duration = Duration::from_millis(500);
/// Time between two passes over what is worn.
const PASS: Duration = Duration::from_secs(1);
/// Passes before a look, or the putting back, is given up on.
const PASSES: u32 = 30;
/// After a look ends on its own (death, a model change) its script may ask
/// again before the clothes start going back.
const GRACE: Duration = Duration::from_secs(2);
/// Tries at one item's colour before it is left as it is.
const COLOUR_TRIES: u8 = 4;

/// What the game is asked, and told. Implemented by the game, and by the
/// tests' stand-in.
pub(super) trait Game {
    fn now(&mut self) -> Instant;
    /// The player's ped and its model.
    fn player(&mut self) -> Option<(Guid, u64)>;
    /// Whether `ped` is known to be gone (not merely unreadable).
    fn gone(&mut self, ped: Guid) -> bool;
    fn dead(&mut self, ped: Guid) -> bool;
    /// Whether the player's model is being changed.
    fn changing(&mut self) -> bool;
    /// What `ped` wears now, if all of it can be read.
    fn read_look(&mut self, ped: Guid) -> Option<Look>;
    /// Whether `item` is clothing the game knows for `ped`'s model.
    fn is_clothing(&mut self, ped: Guid, model: u64, item: u32) -> Option<bool>;
    fn wearing(&mut self, ped: Guid, item: u32) -> Option<bool>;
    /// The colour keys of the named `items` on `ped` now.
    fn colours_now(&mut self, ped: Guid, items: &[u32]) -> Option<Vec<(u32, u32)>>;
    /// The catalogue context `variant` of `item` is valid in on `ped`.
    fn context(&mut self, ped: Guid, item: u32, variant: u32) -> Option<u32>;
    fn take_off(&mut self, ped: Guid, item: u32);
    /// Queues `item` as a script entry (the one place that is done).
    fn enqueue(
        &mut self,
        ped: Guid,
        model: u64,
        item: u32,
        keyed: Option<(u32, u32)>,
    ) -> EnqueueResult;
    fn in_flight(&mut self, ped: Guid, item: u32) -> bool;
    fn take_rejected(&mut self, ped: Guid) -> usize;
    /// Drops what is queued for `ped` that `look` no longer wants.
    fn keep_only(&mut self, ped: Guid, look: &Look);
    fn drop_queued(&mut self, ped: Guid);
    fn say(&mut self, line: String);
}

/// Clothes: item hashes, and the colour key of those that have one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Look {
    pub(crate) items: Vec<u32>,
    pub(crate) variants: Vec<(u32, u32)>,
}

impl Look {
    /// A look a script asks for: 1 to [`MOST_ITEMS`] items, a colour key (not
    /// zero) for at most one of each, and only for items in it.
    pub(crate) fn asked(
        mut items: Vec<u32>,
        mut variants: Vec<(u32, u32)>,
    ) -> Result<Look, String> {
        if items.is_empty() {
            return Err("no items".into());
        }
        if items.len() > MOST_ITEMS || variants.len() > MOST_ITEMS {
            return Err(format!("a look has at most {MOST_ITEMS} items and colours"));
        }
        if items.contains(&0) {
            return Err("0 is not an item".into());
        }
        items.sort_unstable();
        items.dedup();
        variants.sort_unstable();
        variants.dedup();
        for (i, &(item, key)) in variants.iter().enumerate() {
            if key == 0 {
                return Err(format!("{item:08x} has colour 0"));
            }
            if !items.contains(&item) {
                return Err(format!("colour for {item:08x}, which is not in the items"));
            }
            if variants[..i].iter().any(|&(other, _)| other == item) {
                return Err(format!("{item:08x} has two colours"));
            }
        }
        Ok(Look { items, variants })
    }
}

fn colour_of(item: u32, pairs: &[(u32, u32)]) -> Option<u32> {
    pairs.iter().find(|&&(i, _)| i == item).map(|&(_, v)| v)
}

/// The key and catalogue context to put `item` on with. The outer `None` is
/// a colour this ped cannot have.
fn keyed_for(
    g: &mut impl Game,
    ped: Guid,
    item: u32,
    colour: Option<u32>,
) -> Option<Option<(u32, u32)>> {
    match colour {
        Some(v) => g.context(ped, item, v).map(|c| Some((c, v))),
        None => Some(
            g.context(ped, item, BASE_VARIANT)
                .map(|c| (c, BASE_VARIANT)),
        ),
    }
}

enum Put {
    Queued,
    /// Already queued, or no room now: the next pass tries again.
    Later,
    Refused,
}

fn put(g: &mut impl Game, ped: Guid, model: u64, item: u32, keyed: Option<(u32, u32)>) -> Put {
    match g.enqueue(ped, model, item, keyed) {
        EnqueueResult::Queued => Put::Queued,
        EnqueueResult::Duplicate
        | EnqueueResult::PedLimitReached
        | EnqueueResult::GlobalLimitReached => Put::Later,
        EnqueueResult::Invalid => Put::Refused,
    }
}

fn tries_left(tries: &[(u32, u8)], item: u32) -> bool {
    tries
        .iter()
        .find(|t| t.0 == item)
        .is_none_or(|t| t.1 < COLOUR_TRIES)
}

fn spend_try(tries: &mut Vec<(u32, u8)>, item: u32) {
    match tries.iter_mut().find(|t| t.0 == item) {
        Some(t) => t.1 = t.1.saturating_add(1),
        None => tries.push((item, 1)),
    }
}

/// The look a resource wants on the player now.
struct Wanted {
    owner: String,
    look: Look,
    /// Items on at the last pass.
    on: usize,
    settled: bool,
    checked: Option<Instant>,
    passes: u32,
    tries: Vec<(u32, u8)>,
}

/// The clothes going back.
struct Restore {
    not_before: Option<Instant>,
    checked: Option<Instant>,
    passes: u32,
    tries: Vec<(u32, u8)>,
}

impl Restore {
    fn new(not_before: Option<Instant>) -> Restore {
        Restore {
            not_before,
            checked: None,
            passes: 0,
            tries: Vec::new(),
        }
    }
}

/// From the first script dress until the player's own clothes are back.
struct Session {
    ped: Guid,
    model: u64,
    /// What the player wore before the first script dress.
    before: Look,
    /// Everything put on since that the before look did not have.
    touched: Vec<u32>,
    /// Set while no look is wanted.
    restoring: Option<Restore>,
}

#[derive(Default)]
pub(super) struct Own {
    session: Option<Session>,
    wanted: Option<Wanted>,
    last_look: Option<Instant>,
    read: Option<(Instant, Guid, Option<Look>)>,
}

impl Own {
    /// Whether anything is wanted or being put back (the tick has work).
    pub(super) fn busy(&self) -> bool {
        self.session.is_some()
    }

    /// How many items of the wanted look are on, and how many were asked for.
    pub(super) fn done(&self) -> (usize, usize) {
        self.wanted
            .as_ref()
            .map_or((0, 0), |w| (w.on, w.look.items.len()))
    }

    #[cfg(test)]
    pub(super) fn wants(&self, owner: &str) -> bool {
        self.wanted.as_ref().is_some_and(|w| w.owner == owner)
    }

    #[cfg(test)]
    pub(super) fn putting_back(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.restoring.is_some())
    }

    /// As if `owner` had asked for a look on a player.
    #[cfg(test)]
    pub(super) fn want_for_test(&mut self, owner: &str) {
        let ped = Guid { low: 7, high: 7 };
        self.session = Some(Session {
            ped,
            model: 1,
            before: Look::default(),
            touched: vec![1],
            restoring: None,
        });
        self.wanted = Some(Wanted {
            owner: owner.to_owned(),
            look: Look {
                items: vec![1],
                variants: vec![],
            },
            on: 0,
            settled: false,
            checked: None,
            passes: 0,
            tries: Vec::new(),
        });
    }

    /// `skin.outfit()`: what the player wears, read from the game. A read is
    /// kept for a short while, so a script that asks every frame costs one.
    pub(super) fn read(&mut self, g: &mut impl Game) -> Result<Look, String> {
        let now = g.now();
        let (ped, _) = g.player().ok_or("no player yet")?;
        if let Some((at, of, look)) = &self.read
            && *of == ped
            && now.saturating_duration_since(*at) < READ_KEPT
        {
            return look
                .clone()
                .ok_or_else(|| "your clothes cannot be read now".into());
        }
        let look = g.read_look(ped);
        self.read = Some((now, ped, look.clone()));
        look.ok_or_else(|| "your clothes cannot be read now".into())
    }

    /// `skin.outfit(look)` from `owner`. Asking for the look this resource
    /// already wants changes nothing. A refusal leaves nothing behind.
    pub(super) fn ask(&mut self, g: &mut impl Game, owner: &str, look: Look) -> Result<(), String> {
        if self
            .wanted
            .as_ref()
            .is_some_and(|w| w.owner == owner && w.look == look)
        {
            return Ok(());
        }
        let now = g.now();
        let (ped, model) = g.player().ok_or("no player yet")?;
        if self
            .last_look
            .is_some_and(|at| now.saturating_duration_since(at) < BETWEEN_LOOKS)
        {
            return Err("too fast: wait a moment between two looks".into());
        }
        if self
            .session
            .as_ref()
            .is_some_and(|s| (s.ped, s.model) != (ped, model))
        {
            let gone = self.session.as_ref().is_some_and(|s| g.gone(s.ped));
            if !gone {
                return Err("your own clothes are not back on yet".into());
            }
            self.session = None;
            self.wanted = None;
        }
        if g.dead(ped) {
            return Err("you are dead".into());
        }
        if g.changing() {
            return Err("your model is changing".into());
        }
        for &item in &look.items {
            match g.is_clothing(ped, model, item) {
                Some(true) => {}
                Some(false) => return Err(format!("{item:08x} is not clothing")),
                None => return Err(format!("{item:08x} cannot be checked now")),
            }
        }
        // The first dress keeps what the player wears; a later one never
        // replaces it with what a script put on.
        let (before, mut touched) = match &self.session {
            Some(s) => (s.before.clone(), s.touched.clone()),
            None => (
                g.read_look(ped)
                    .ok_or("your clothes cannot be read, so they could not be put back")?,
                Vec::new(),
            ),
        };
        for &item in &look.items {
            if !before.items.contains(&item) && !touched.contains(&item) {
                touched.push(item);
            }
        }
        if touched.len() > MOST_TOUCHED {
            return Err(format!(
                "more than {MOST_TOUCHED} different items put on since the server dressed you"
            ));
        }
        self.session = Some(Session {
            ped,
            model,
            before,
            touched,
            restoring: None,
        });
        g.keep_only(ped, &look);
        self.last_look = Some(now);
        self.wanted = Some(Wanted {
            owner: owner.to_owned(),
            look,
            on: 0,
            settled: false,
            checked: None,
            passes: 0,
            tries: Vec::new(),
        });
        Ok(())
    }

    /// The resource `owner` stopped, failed to start, or its connection
    /// ended: what it wanted is no longer wanted, and the clothes go back.
    /// Another resource's look stays.
    pub(super) fn release(&mut self, owner: &str, drop_queued: impl FnOnce(Guid)) {
        if !self.wanted.as_ref().is_some_and(|w| w.owner == owner) {
            return;
        }
        self.wanted = None;
        if let Some(s) = &mut self.session {
            drop_queued(s.ped);
            s.restoring = Some(Restore::new(None));
        }
    }

    /// The look ends without its resource letting go.
    fn end_look(&mut self, g: &mut impl Game, now: Instant) {
        if self.wanted.take().is_none() {
            return;
        }
        if let Some(s) = &mut self.session {
            g.drop_queued(s.ped);
            s.restoring = Some(Restore::new(Some(now + GRACE)));
        }
    }

    /// One game tick: moves the wanted look or the putting back on.
    pub(super) fn tick(&mut self, g: &mut impl Game) {
        let Some((ped, model)) = self.session.as_ref().map(|s| (s.ped, s.model)) else {
            self.wanted = None;
            return;
        };
        let now = g.now();
        // No player to read for a moment (a load): wait, nothing is decided.
        let Some(player) = g.player() else { return };
        if player != (ped, model) {
            // The model changed, or the player is in another ped: that look is over.
            self.end_look(g, now);
            if g.gone(ped) {
                // Nothing to put back on a ped that is gone.
                g.drop_queued(ped);
                g.say(
                    "outfit: the character the server dressed is gone; nothing to put back".into(),
                );
                self.session = None;
            }
            return;
        }
        if g.dead(ped) || g.changing() {
            self.end_look(g, now);
            return;
        }
        if self.wanted.is_some() {
            self.dress(g, now, ped, model);
        } else {
            // Nobody wants a look: the clothes go back, whichever way it came.
            if let Some(s) = self.session.as_mut().filter(|s| s.restoring.is_none()) {
                s.restoring = Some(Restore::new(None));
            }
            self.put_back(g, now, ped, model);
        }
    }

    fn dress(&mut self, g: &mut impl Game, now: Instant, ped: Guid, model: u64) {
        let Some(w) = &mut self.wanted else { return };
        if w.settled
            || w.passes >= PASSES
            || w.checked
                .is_some_and(|at| now.saturating_duration_since(at) < PASS)
        {
            return;
        }
        w.checked = Some(now);
        w.passes += 1;
        let colours = if w.look.variants.is_empty() {
            None
        } else {
            g.colours_now(ped, &w.look.items)
        };
        let mut rejected = g.take_rejected(ped);
        let (mut on, mut right) = (0, true);
        for &item in &w.look.items {
            let wanted_colour = colour_of(item, &w.look.variants);
            match g.wearing(ped, item) {
                Some(true) => {
                    on += 1;
                    let Some(v) = wanted_colour else { continue };
                    let now_colour = colours.as_ref().and_then(|c| colour_of(item, c));
                    if now_colour.is_some() && now_colour != Some(v) {
                        right = false;
                        if tries_left(&w.tries, item) {
                            spend_try(&mut w.tries, item);
                            match keyed_for(g, ped, item, Some(v)) {
                                Some(keyed) => {
                                    put(g, ped, model, item, keyed);
                                }
                                None => rejected += 1,
                            }
                        }
                    }
                }
                Some(false) => {
                    right = false;
                    if g.in_flight(ped, item) {
                        continue;
                    }
                    match keyed_for(g, ped, item, wanted_colour) {
                        Some(keyed) => {
                            if matches!(put(g, ped, model, item, keyed), Put::Refused) {
                                rejected += 1;
                            }
                        }
                        None => rejected += 1,
                    }
                }
                None => right = false,
            }
        }
        w.on = on;
        w.settled = on == w.look.items.len() && right;
        if w.settled || rejected > 0 || w.passes >= PASSES {
            let line = format!(
                "ev=outfit_own want={} on={on} rejected={rejected} settled={}",
                w.look.items.len(),
                u8::from(w.settled)
            );
            g.say(line);
        }
    }

    fn put_back(&mut self, g: &mut impl Game, now: Instant, ped: Guid, model: u64) {
        let Some(s) = &mut self.session else { return };
        let Some(r) = &mut s.restoring else { return };
        if r.not_before.is_some_and(|at| now < at)
            || r.checked
                .is_some_and(|at| now.saturating_duration_since(at) < PASS)
        {
            return;
        }
        if s.before.items.is_empty() {
            // Nothing could be read before the first dress (a borrowed model reads
            // no items): taking these off would leave the player bare.
            g.drop_queued(ped);
            g.say("ev=outfit_own_restore items=0 kept=1".into());
            self.session = None;
            return;
        }
        r.checked = Some(now);
        r.passes += 1;
        if r.passes > PASSES {
            g.drop_queued(ped);
            g.say("ev=outfit_own_restore gave_up=1".into());
            self.session = None;
            return;
        }
        let colours = if s.before.variants.is_empty() {
            None
        } else {
            g.colours_now(ped, &s.before.items)
        };
        let _ = g.take_rejected(ped);
        let (mut on, mut right) = (0, true);
        for &item in &s.before.items {
            let wanted_colour = colour_of(item, &s.before.variants);
            match g.wearing(ped, item) {
                Some(true) => {
                    on += 1;
                    let Some(v) = wanted_colour else { continue };
                    let now_colour = colours.as_ref().and_then(|c| colour_of(item, c));
                    if now_colour.is_some() && now_colour != Some(v) {
                        right = false;
                        if tries_left(&r.tries, item) {
                            spend_try(&mut r.tries, item);
                            if let Some(keyed) = keyed_for(g, ped, item, Some(v)) {
                                put(g, ped, model, item, keyed);
                            }
                        }
                    }
                }
                Some(false) => {
                    right = false;
                    if !g.in_flight(ped, item)
                        && let Some(keyed) = keyed_for(g, ped, item, wanted_colour)
                    {
                        put(g, ped, model, item, keyed);
                    }
                }
                None => right = false,
            }
        }
        // Only with every one of the player's own items on again is anything
        // taken off, and only what this module put on.
        if on != s.before.items.len() || !right {
            return;
        }
        let mut left = false;
        for &item in &s.touched {
            match g.wearing(ped, item) {
                Some(true) => {
                    g.take_off(ped, item);
                    left = true;
                }
                Some(false) => left |= g.in_flight(ped, item),
                None => left = true,
            }
        }
        if !left {
            g.say(format!(
                "ev=outfit_own_restore items={} removed={}",
                s.before.items.len(),
                s.touched.len()
            ));
            self.session = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    const MODEL: u64 = 0x6b13_b6b4_3f95_9856;
    const OTHER_MODEL: u64 = 0xfbf1_dae4_1545_b75d;
    const ME: Guid = Guid { low: 1, high: 1 };
    const HAT: u32 = 0x11;
    const COAT: u32 = 0x12;
    const SHOES: u32 = 0x13;
    const UNIFORM: u32 = 0x21;
    const BADGE: u32 = 0x22;
    const CAP: u32 = 0x23;
    const WEAPON: u32 = 0x99;

    #[derive(Debug, PartialEq, Eq, Clone)]
    enum Op {
        Queued(Guid, u32, Option<(u32, u32)>),
        TakeOff(Guid, u32),
        DropQueued(Guid),
    }

    /// The game as the tests need it: what is worn, and what a queued item
    /// does once the queue commits it (`commit`).
    struct Fake {
        t: Instant,
        player: Option<(Guid, u64)>,
        dead: bool,
        changing: bool,
        gone: HashSet<Guid>,
        worn: HashSet<u32>,
        colours: HashMap<u32, u32>,
        clothing: HashSet<u32>,
        unknown: HashSet<u32>,
        queued: Vec<(Guid, u32, Option<(u32, u32)>)>,
        room: usize,
        ops: Vec<Op>,
        reads: usize,
        checks: usize,
        unreadable: bool,
        said: Vec<String>,
        /// Items the game never shows as worn however often asked.
        stuck: HashSet<u32>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                t: Instant::now(),
                player: Some((ME, MODEL)),
                dead: false,
                changing: false,
                gone: HashSet::new(),
                worn: HashSet::from([HAT, COAT, SHOES]),
                colours: HashMap::from([(COAT, 7)]),
                clothing: HashSet::from([HAT, COAT, SHOES, UNIFORM, BADGE, CAP]),
                unknown: HashSet::new(),
                queued: Vec::new(),
                room: 20,
                ops: Vec::new(),
                reads: 0,
                checks: 0,
                unreadable: false,
                said: Vec::new(),
                stuck: HashSet::new(),
            }
        }

        fn wait(&mut self, ms: u64) {
            self.t += Duration::from_millis(ms);
        }

        /// The queue commits everything it holds for the player.
        fn commit(&mut self) {
            for (_, item, keyed) in std::mem::take(&mut self.queued) {
                if self.stuck.contains(&item) {
                    continue;
                }
                self.worn.insert(item);
                if let Some((_, v)) = keyed
                    && v != BASE_VARIANT
                {
                    self.colours.insert(item, v);
                }
            }
        }
    }

    impl Game for Fake {
        fn now(&mut self) -> Instant {
            self.t
        }
        fn player(&mut self) -> Option<(Guid, u64)> {
            self.player
        }
        fn gone(&mut self, ped: Guid) -> bool {
            self.gone.contains(&ped)
        }
        fn dead(&mut self, _: Guid) -> bool {
            self.dead
        }
        fn changing(&mut self) -> bool {
            self.changing
        }
        fn read_look(&mut self, _: Guid) -> Option<Look> {
            self.reads += 1;
            if self.unreadable {
                return None;
            }
            let mut items: Vec<u32> = self.worn.iter().copied().collect();
            items.sort_unstable();
            let mut variants: Vec<(u32, u32)> = self
                .colours
                .iter()
                .filter(|(i, _)| items.contains(i))
                .map(|(&i, &v)| (i, v))
                .collect();
            variants.sort_unstable();
            Some(Look { items, variants })
        }
        fn is_clothing(&mut self, _: Guid, _: u64, item: u32) -> Option<bool> {
            self.checks += 1;
            if self.unknown.contains(&item) {
                return None;
            }
            Some(self.clothing.contains(&item))
        }
        fn wearing(&mut self, _: Guid, item: u32) -> Option<bool> {
            Some(self.worn.contains(&item))
        }
        fn colours_now(&mut self, _: Guid, items: &[u32]) -> Option<Vec<(u32, u32)>> {
            Some(
                self.colours
                    .iter()
                    .filter(|(i, _)| items.contains(i))
                    .map(|(&i, &v)| (i, v))
                    .collect(),
            )
        }
        fn context(&mut self, _: Guid, _: u32, _: u32) -> Option<u32> {
            Some(1)
        }
        fn take_off(&mut self, ped: Guid, item: u32) {
            self.ops.push(Op::TakeOff(ped, item));
            self.worn.remove(&item);
            self.colours.remove(&item);
        }
        fn enqueue(
            &mut self,
            ped: Guid,
            _: u64,
            item: u32,
            keyed: Option<(u32, u32)>,
        ) -> EnqueueResult {
            if self.queued.iter().any(|q| q.1 == item && q.2 == keyed) {
                return EnqueueResult::Duplicate;
            }
            if self.queued.len() >= self.room {
                return EnqueueResult::PedLimitReached;
            }
            self.queued.push((ped, item, keyed));
            self.ops.push(Op::Queued(ped, item, keyed));
            EnqueueResult::Queued
        }
        fn in_flight(&mut self, _: Guid, item: u32) -> bool {
            self.queued.iter().any(|q| q.1 == item)
        }
        fn take_rejected(&mut self, _: Guid) -> usize {
            0
        }
        fn keep_only(&mut self, _: Guid, look: &Look) {
            self.queued.retain(|q| look.items.contains(&q.1));
        }
        fn drop_queued(&mut self, ped: Guid) {
            self.queued.clear();
            self.ops.push(Op::DropQueued(ped));
        }
        fn say(&mut self, line: String) {
            self.said.push(line);
        }
    }

    fn look(items: &[u32]) -> Look {
        Look::asked(items.to_vec(), vec![]).unwrap()
    }

    /// Runs passes (a second apart, the queue committing between them) until
    /// `until` holds, at most `PASSES` of them.
    fn run(own: &mut Own, g: &mut Fake, until: impl Fn(&Own, &Fake) -> bool) {
        for _ in 0..PASSES {
            own.tick(g);
            g.commit();
            if until(own, g) {
                return;
            }
            g.wait(1_100);
        }
        panic!("did not settle: {:?}", g.said);
    }

    fn dressed(own: &mut Own, g: &mut Fake, who: &str, items: &[u32]) {
        own.ask(g, who, look(items)).unwrap();
        run(own, g, |o, _| o.done().0 == items.len());
        g.wait(300);
    }

    // --- the look a script may ask for -------------------------------------

    #[test]
    fn a_look_has_one_to_thirty_two_items_and_colours_only_for_them() {
        assert!(Look::asked(vec![], vec![]).is_err());
        assert!(Look::asked(vec![0], vec![]).is_err());
        assert!(Look::asked((1..=33).collect(), vec![]).is_err());
        assert!(Look::asked((1..=32).collect(), vec![]).is_ok());
        assert!(Look::asked(vec![1], (1..=33).map(|i| (1, i)).collect()).is_err());
        assert!(Look::asked(vec![1], vec![(2, 5)]).is_err());
        assert!(Look::asked(vec![1], vec![(1, 0)]).is_err());
        assert!(Look::asked(vec![1], vec![(1, 5), (1, 6)]).is_err());
        // The same list in another order is the same look.
        assert_eq!(
            Look::asked(vec![3, 1, 2, 2], vec![(2, 9), (1, 8)]).unwrap(),
            Look::asked(vec![1, 2, 3], vec![(1, 8), (2, 9)]).unwrap()
        );
    }

    // --- asking ---------------------------------------------------------------

    #[test]
    fn only_clothing_is_taken_and_a_refusal_leaves_nothing_behind() {
        let mut g = Fake::new();
        let mut own = Own::default();
        let why = own
            .ask(&mut g, "shop", look(&[UNIFORM, WEAPON]))
            .unwrap_err();
        assert!(why.contains("is not clothing"), "{why}");
        g.unknown.insert(BADGE);
        assert!(
            own.ask(&mut g, "shop", look(&[BADGE]))
                .unwrap_err()
                .contains("cannot be checked")
        );
        assert!(!own.busy() && !own.wants("shop"));
        assert_eq!(
            g.reads, 0,
            "nothing was read, kept or queued for a refused look"
        );
        assert!(g.ops.is_empty());
    }

    #[test]
    fn it_refuses_with_no_player_when_dead_changing_or_unreadable() {
        let mut own = Own::default();
        let mut g = Fake::new();
        g.player = None;
        assert!(own.ask(&mut g, "shop", look(&[UNIFORM])).is_err());
        g.player = Some((ME, MODEL));
        g.dead = true;
        assert!(
            own.ask(&mut g, "shop", look(&[UNIFORM]))
                .unwrap_err()
                .contains("dead")
        );
        g.dead = false;
        g.changing = true;
        assert!(
            own.ask(&mut g, "shop", look(&[UNIFORM]))
                .unwrap_err()
                .contains("changing")
        );
        g.changing = false;
        // What the player wears cannot be read, so it could not be put back.
        g.unreadable = true;
        assert!(
            own.ask(&mut g, "shop", look(&[UNIFORM]))
                .unwrap_err()
                .contains("put back")
        );
        assert!(!own.busy());
        g.unreadable = false;
        assert!(own.ask(&mut g, "shop", look(&[UNIFORM])).is_ok());
    }

    #[test]
    fn asking_for_the_look_already_wanted_does_nothing_and_costs_nothing() {
        let mut g = Fake::new();
        let mut own = Own::default();
        own.ask(&mut g, "shop", look(&[UNIFORM, BADGE])).unwrap();
        let (reads, checks) = (g.reads, g.checks);
        for _ in 0..1_000 {
            // Every frame, in another order too.
            own.ask(&mut g, "shop", look(&[BADGE, UNIFORM])).unwrap();
        }
        assert_eq!((g.reads, g.checks), (reads, checks));
        assert!(g.ops.is_empty());
        own.tick(&mut g);
        let queued = g.ops.len();
        for _ in 0..1_000 {
            own.ask(&mut g, "shop", look(&[UNIFORM, BADGE])).unwrap();
        }
        assert_eq!(g.ops.len(), queued);
    }

    #[test]
    fn different_looks_are_taken_a_few_times_a_second_at_most() {
        let mut g = Fake::new();
        let mut own = Own::default();
        own.ask(&mut g, "shop", look(&[UNIFORM])).unwrap();
        assert!(
            own.ask(&mut g, "shop", look(&[BADGE]))
                .unwrap_err()
                .contains("too fast")
        );
        assert_eq!(own.done().1, 1);
        g.wait(260);
        assert!(own.ask(&mut g, "shop", look(&[BADGE, CAP])).is_ok());
        assert_eq!(own.done().1, 2);
    }

    #[test]
    fn the_players_clothes_are_read_once_a_while_for_a_script_that_reads_every_frame() {
        let mut g = Fake::new();
        let mut own = Own::default();
        let first = own.read(&mut g).unwrap();
        for _ in 0..100 {
            assert_eq!(own.read(&mut g).unwrap(), first);
        }
        assert_eq!(g.reads, 1);
        g.wait(600);
        own.read(&mut g).unwrap();
        assert_eq!(g.reads, 2);
        // An unreadable wardrobe is an answer too, and is kept as briefly.
        g.unreadable = true;
        g.wait(600);
        assert!(own.read(&mut g).is_err());
        assert!(own.read(&mut g).is_err());
        assert_eq!(g.reads, 3);
    }

    #[test]
    fn at_most_two_hundred_and_fifty_six_different_items_are_put_on_in_a_session() {
        let mut g = Fake::new();
        let mut own = Own::default();
        let mut next = 0x1000u32;
        let mut ask = |own: &mut Own, g: &mut Fake| {
            let items: Vec<u32> = (next..next + 32).collect();
            next += 32;
            g.clothing.extend(items.iter().copied());
            g.wait(300);
            own.ask(g, "shop", Look::asked(items, vec![]).unwrap())
        };
        for _ in 0..8 {
            assert!(ask(&mut own, &mut g).is_ok());
        }
        assert!(ask(&mut own, &mut g).unwrap_err().contains("256"));
    }

    // --- putting on ---------------------------------------------------------

    #[test]
    fn it_puts_clothes_on_through_the_queue_and_never_takes_anything_off() {
        let mut g = Fake::new();
        let mut own = Own::default();
        g.room = 2;
        own.ask(&mut g, "shop", look(&[UNIFORM, BADGE, CAP]))
            .unwrap();
        assert_eq!(own.done(), (0, 3));
        run(&mut own, &mut g, |o, _| o.done() == (3, 3));
        assert!(g.worn.is_superset(&HashSet::from([UNIFORM, BADGE, CAP])));
        // The player's own clothes stay: this only puts on.
        assert!(g.worn.is_superset(&HashSet::from([HAT, COAT, SHOES])));
        assert!(!g.ops.iter().any(|op| matches!(op, Op::TakeOff(..))));
        // Settled: more passes do nothing at all.
        let before = g.ops.len();
        for _ in 0..5 {
            g.wait(1_100);
            own.tick(&mut g);
        }
        assert_eq!(g.ops.len(), before);
    }

    #[test]
    fn a_colour_is_put_on_with_its_key_and_set_right_when_it_came_out_wrong() {
        let mut g = Fake::new();
        let mut own = Own::default();
        g.colours.insert(UNIFORM, 5);
        g.worn.insert(UNIFORM);
        let asked = Look::asked(vec![UNIFORM, BADGE], vec![(UNIFORM, 9), (BADGE, 4)]).unwrap();
        own.ask(&mut g, "shop", asked).unwrap();
        run(&mut own, &mut g, |o, _| o.done() == (2, 2));
        assert!(g.ops.contains(&Op::Queued(ME, UNIFORM, Some((1, 9)))));
        assert!(g.ops.contains(&Op::Queued(ME, BADGE, Some((1, 4)))));
        assert_eq!(g.colours.get(&UNIFORM), Some(&9));
    }

    #[test]
    fn a_new_look_drops_what_the_old_one_still_had_queued() {
        let mut g = Fake::new();
        let mut own = Own::default();
        own.ask(&mut g, "shop", look(&[UNIFORM, BADGE])).unwrap();
        own.tick(&mut g);
        assert_eq!(g.queued.len(), 2);
        g.wait(300);
        own.ask(&mut g, "shop", look(&[CAP])).unwrap();
        assert!(
            g.queued.is_empty(),
            "the old look's items are no longer wanted"
        );
    }

    // --- putting back -------------------------------------------------------

    fn back_to_before(g: &Fake) -> bool {
        g.worn == HashSet::from([HAT, COAT, SHOES]) && g.colours.get(&COAT) == Some(&7)
    }

    #[test]
    fn when_the_resource_lets_go_the_players_own_clothes_come_back() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM, BADGE]);
        assert!(g.worn.contains(&UNIFORM));
        // The server's coat replaced the player's: it is gone from them.
        g.worn.remove(&COAT);
        g.colours.remove(&COAT);
        let mut dropped = vec![];
        own.release("shop", |p| dropped.push(p));
        assert_eq!(dropped, [ME]);
        assert_eq!(own.done(), (0, 0));
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(back_to_before(&g), "{:?}", g.worn);
    }

    #[test]
    fn nothing_comes_off_before_every_one_of_the_players_items_is_on() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM, BADGE]);
        g.worn.remove(&HAT);
        g.worn.remove(&SHOES);
        own.release("shop", |_| {});
        // The game is slow to show the hat: the server's items stay on.
        g.stuck.insert(HAT);
        for _ in 0..5 {
            own.tick(&mut g);
            g.commit();
            g.wait(1_100);
        }
        assert!(
            !g.ops.iter().any(|op| matches!(op, Op::TakeOff(..))),
            "bare while the hat was not on"
        );
        assert!(g.worn.contains(&UNIFORM) && g.worn.contains(&BADGE));
        g.stuck.clear();
        run(&mut own, &mut g, |o, _| !o.busy());
        let first_off = g
            .ops
            .iter()
            .position(|op| matches!(op, Op::TakeOff(..)))
            .unwrap();
        let last_put = g
            .ops
            .iter()
            .rposition(|op| matches!(op, Op::Queued(_, HAT | SHOES, _)))
            .unwrap();
        assert!(last_put < first_off, "{:?}", g.ops);
        assert!(back_to_before(&g));
    }

    #[test]
    fn only_what_the_script_put_on_is_taken_off() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM]);
        // A garment the player put on themselves meanwhile is not ours.
        g.worn.insert(CAP);
        own.release("shop", |_| {});
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(g.worn.contains(&CAP));
        let offs: Vec<_> = g
            .ops
            .iter()
            .filter(|op| matches!(op, Op::TakeOff(..)))
            .collect();
        assert_eq!(offs, [&Op::TakeOff(ME, UNIFORM)]);
    }

    #[test]
    fn the_kept_look_is_the_one_before_the_first_dress_not_a_later_one() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM]);
        g.wait(300);
        dressed(&mut own, &mut g, "shop", &[BADGE]);
        own.release("shop", |_| {});
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(back_to_before(&g), "both looks went: {:?}", g.worn);
    }

    #[test]
    fn a_look_taken_over_by_another_resource_goes_back_only_when_that_one_lets_go() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM]);
        dressed(&mut own, &mut g, "police", &[BADGE]);
        assert!(own.wants("police") && !own.wants("shop"));
        // The first one stopping is not the owner of the look any more.
        own.release("shop", |_| panic!("not its look"));
        assert!(!own.putting_back());
        own.tick(&mut g);
        assert!(own.wants("police"));
        own.release("police", |_| {});
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(back_to_before(&g));
    }

    #[test]
    fn a_resource_that_restarts_asks_again_without_losing_the_players_clothes() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM]);
        own.release("shop", |_| {});
        // Back before the first pass of putting the clothes back.
        g.wait(300);
        dressed(&mut own, &mut g, "shop", &[UNIFORM]);
        assert!(!own.putting_back());
        own.release("shop", |_| {});
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(back_to_before(&g), "the kept look is still the original");
    }

    #[test]
    fn a_failed_start_that_never_asked_leaves_nothing_to_put_back() {
        let mut g = Fake::new();
        let mut own = Own::default();
        own.release("broken", |_| panic!("it asked for nothing"));
        assert!(!own.busy());
        own.tick(&mut g);
        assert!(g.ops.is_empty());
    }

    #[test]
    fn a_start_that_asked_and_then_failed_puts_the_clothes_back() {
        // `release` is what the failed-start path calls for that resource.
        let mut g = Fake::new();
        let mut own = Own::default();
        own.ask(&mut g, "shop", look(&[UNIFORM, BADGE])).unwrap();
        run(&mut own, &mut g, |o, _| o.done().0 == 2);
        own.release("shop", |p| g.drop_queued(p));
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(back_to_before(&g));
    }

    // --- the look ending on its own ---------------------------------------

    #[test]
    fn death_ends_the_look_and_the_clothes_go_back_once_alive() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM, BADGE]);
        g.dead = true;
        own.tick(&mut g);
        assert_eq!(own.done(), (0, 0), "the look is over");
        assert!(own.putting_back());
        let ops = g.ops.len();
        for _ in 0..5 {
            g.wait(1_100);
            own.tick(&mut g);
            g.commit();
        }
        assert_eq!(g.ops.len(), ops, "nothing is done while dead: {:?}", g.ops);
        assert_eq!(g.ops.last(), Some(&Op::DropQueued(ME)));
        g.dead = false;
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(back_to_before(&g));
    }

    #[test]
    fn a_player_whose_own_clothes_could_not_be_read_is_not_left_bare() {
        let mut g = Fake::new();
        g.worn.clear(); // a borrowed model: the game lists nothing it wears
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM, BADGE]);
        g.dead = true;
        own.tick(&mut g);
        g.dead = false;
        g.wait(3_000);
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(!g.ops.iter().any(|o| matches!(o, Op::TakeOff(..))), "{:?}", g.ops);
        // Its script dresses them again as before.
        own.ask(&mut g, "shop", look(&[UNIFORM])).unwrap();
        run(&mut own, &mut g, |o, _| o.done() == (1, 1));
    }

    #[test]
    fn a_script_may_ask_again_after_a_respawn_and_keeps_the_original_before_look() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM]);
        g.dead = true;
        own.tick(&mut g);
        g.dead = false;
        g.wait(300);
        own.ask(&mut g, "shop", look(&[UNIFORM])).unwrap();
        assert!(!own.putting_back());
        own.release("shop", |_| {});
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(back_to_before(&g));
    }

    #[test]
    fn a_model_change_ends_the_look_and_nothing_is_put_on_the_new_ped() {
        let other = Guid { low: 2, high: 2 };
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM, BADGE]);
        // The player becomes another ped; the old one is hidden, still dressed.
        g.player = Some((other, OTHER_MODEL));
        let ops = g.ops.len();
        for _ in 0..5 {
            g.wait(1_100);
            own.tick(&mut g);
            g.commit();
        }
        assert_eq!(own.done(), (0, 0));
        assert!(
            g.ops[ops..]
                .iter()
                .all(|op| matches!(op, Op::DropQueued(_))),
            "{:?}",
            &g.ops[ops..]
        );
        assert!(own.busy(), "the hidden ped is still to be put back");
        // A script cannot dress the new ped meanwhile.
        g.wait(300);
        assert!(
            own.ask(&mut g, "shop", look(&[CAP]))
                .unwrap_err()
                .contains("not back")
        );
        // Home again: the clothes go back.
        g.player = Some((ME, MODEL));
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(back_to_before(&g));
    }

    #[test]
    fn a_moment_with_no_player_to_read_decides_nothing() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM]);
        g.player = None;
        let ops = g.ops.len();
        for _ in 0..5 {
            g.wait(1_100);
            own.tick(&mut g);
        }
        assert_eq!(own.done(), (1, 1), "the look is still wanted");
        assert!(!own.putting_back());
        assert_eq!(g.ops.len(), ops);
    }

    #[test]
    fn a_session_nobody_wants_a_look_for_still_puts_the_clothes_back() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM]);
        own.wanted = None;
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(back_to_before(&g));
    }

    #[test]
    fn a_ped_that_is_gone_has_nothing_to_put_back() {
        let other = Guid { low: 2, high: 2 };
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM]);
        g.player = Some((other, MODEL));
        g.gone.insert(ME);
        own.tick(&mut g);
        assert!(!own.busy());
        let ops = g.ops.len();
        g.wait(5_000);
        own.tick(&mut g);
        assert_eq!(g.ops.len(), ops);
        // The new ped is dressed with a fresh kept look.
        g.wait(300);
        assert!(own.ask(&mut g, "shop", look(&[BADGE])).is_ok());
    }

    #[test]
    fn a_model_change_under_way_ends_the_look_too() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM]);
        g.changing = true;
        own.tick(&mut g);
        assert_eq!(own.done(), (0, 0));
        assert!(own.putting_back());
        g.changing = false;
        run(&mut own, &mut g, |o, _| !o.busy());
        assert!(back_to_before(&g));
    }

    #[test]
    fn the_putting_back_is_given_up_after_a_while_and_says_so() {
        let mut g = Fake::new();
        let mut own = Own::default();
        dressed(&mut own, &mut g, "shop", &[UNIFORM]);
        g.worn.remove(&HAT);
        g.stuck.insert(HAT);
        own.release("shop", |_| {});
        for _ in 0..=PASSES + 1 {
            own.tick(&mut g);
            g.commit();
            g.wait(1_100);
        }
        assert!(!own.busy());
        assert!(g.said.iter().any(|l| l.contains("gave_up=1")));
        assert!(
            !g.ops.iter().any(|op| matches!(op, Op::TakeOff(..))),
            "never bare"
        );
    }
}
