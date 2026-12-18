//! Looks made to measure for the people a script places (`peds.place` with
//! `pieces`): what the game needs before such a ped can be made, and what has
//! to stay for as long as one is there.
//!
//! - A look's pieces are only found while the catalogue of its model is
//!   loaded, and a ped made to measure keeps no more of it than what it wears.
//!   So an ordinary ped of the model, hidden and held, stands by while looks of
//!   that model are asked for ([`Helper`]).
//! - The game reads a look again after its ped is made, and has room for some
//!   125 of them: each is given back once its ped is gone.
//! - Nothing we can read tells whether a ped asked for is still to come. But a
//!   ped says which look it was made from ([`crate::outfit::made_from`]), and
//!   no two looks there are have the same name: so it is known for certain
//!   whose a ped is, however late it comes and wherever it stands. A look is
//!   given back when every ped asked for in it has come and is gone.
//! - Until then it is kept, and the same person asked for again is made from
//!   it ([`Shop::again`]): trying again takes no more of the game's room.
//!   A look whose ped may still come is never given back, as nothing says
//!   it won't: such looks are bounded instead, [`MOST_OPEN_HERE`] on a spot
//!   and [`MOST_LOOKS`] in all, and past that new ones are refused.
//! - One that comes late is taken away, again and again if need be, and its
//!   look is held until the game says it is gone ([`Shop::retire`]).
//! - That holds over an update too: FasterMP unloads without knowing that its
//!   people are gone, and one it asked for may come after it. So no look is
//!   given back then: they are left to the FasterMP loaded next, with the
//!   tries left to take away those that came late ([`adopt`]).

use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use larp_mod_api::{Args, Guid, Mod, Vector3, game, natives as n};

use crate::outfit::made::{self, Made};
use crate::world;

/// Pieces and their states, as a script asked for them.
type Pieces = Vec<(u32, u32)>;

/// The most looks remembered beside those in use: more than people can be
/// asked for at once.
const MOST_ORDERS: usize = 128;
/// How long a piece may be missing with the helper there: a catalogue comes a
/// moment after the ped it belongs to.
const CATALOGUE_WAIT: Duration = Duration::from_secs(3);
/// How long a helper is looked for, and how long one stays with no look asked.
const FIND_FOR: Duration = Duration::from_secs(6);
const IDLE: Duration = Duration::from_secs(30);
/// How far from where it was asked for a new ped is taken to be the helper.
const FOUND_WITHIN: f32 = 2.5;
/// How far over the player it is kept.
const ABOVE: f32 = 40.0;
/// How long a look outlives its ped.
const LOOK_KEPT: Duration = Duration::from_secs(10);
/// The most looks in all: the game has room for some 125. Past that, new
/// looks are refused until one goes back.
const MOST_LOOKS: usize = 120;
/// The most looks kept for one spot whose ped never came, and how near two
/// places are the same spot.
const MOST_OPEN_HERE: usize = 4;
const SAME_SPOT: f32 = 1.5;
/// How many times one that came late is asked to go, each after the game's
/// own wait between two deletes of the same ped.
const MOST_TRIES: u32 = 5;

struct Order {
    pieces: Pieces,
    used: Instant,
    failed: Option<Failed>,
}

/// Why a look can't be made, and the pieces the model doesn't have.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Failed {
    pub why: &'static str,
    pub unknown: Vec<u32>,
}

struct Helper {
    model: u64,
    used: Instant,
    state: HelperState,
}

enum HelperState {
    Asked {
        at: Vector3,
        before: HashSet<Guid>,
        since: Instant,
    },
    Here {
        ped: Guid,
        since: Instant,
    },
}

/// One that came late, being taken away: its look is held until the game says
/// it is gone.
#[derive(Debug, PartialEq)]
struct Retiring {
    ped: Guid,
    /// How many times it was asked to go, and when it may be asked again.
    tries: u32,
    next: Instant,
}

/// A look the game has for us, and the peds asked for in it.
#[derive(Debug, PartialEq)]
struct Look {
    made: Made,
    /// What it was made for: its order's key, the model and the last place.
    key: u64,
    model: u64,
    at: [f32; 3],
    /// How many peds asked for in it haven't come.
    open: u32,
    /// Those that came, and when each was last seen.
    peds: Vec<(Guid, Instant)>,
}

#[derive(Default)]
struct Shop {
    orders: BTreeMap<u64, Order>,
    helpers: Vec<Helper>,
    looks: Vec<Look>,
    /// The number of the last request, and the name of its look while its ped
    /// is looked out for where it was asked for.
    requests: u64,
    asking: Option<[u32; 2]>,
    looked: Option<Instant>,
    /// The looks held, and those of them waiting for a ped, as last logged.
    told: (usize, usize),
    /// Those that came late and are not gone yet.
    retiring: Vec<Retiring>,
}

static SHOP: Mutex<Option<Shop>> = Mutex::new(None);

fn shop() -> MutexGuard<'static, Option<Shop>> {
    SHOP.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Works on the shop with its lock free: the game, and the other parts of
/// sixm asked whose a ped is, may ask [`is_helper`] meanwhile.
fn with_shop<T>(f: impl FnOnce(&mut Shop) -> T) -> T {
    let mut mine = shop().take().unwrap_or_default();
    let out = f(&mut mine);
    *shop() = Some(mine);
    out
}

/// Remembers a look, and gives the key it is asked for by: the same pieces on
/// the same model have the same key. What one model lacks another may have.
/// Nothing is forgotten here but in [`tick`], which knows what is in use.
pub(crate) fn order(model: u64, pieces: Pieces) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    (model, &pieces).hash(&mut hasher);
    let key = hasher.finish();
    let mut lock = shop();
    let orders = &mut lock.get_or_insert_default().orders;
    let now = Instant::now();
    orders
        .entry(key)
        .or_insert(Order {
            pieces,
            used: now,
            failed: None,
        })
        .used = now;
    key
}

/// Forgets the looks asked for longest ago while there are too many, but none
/// that is `live`: someone placed in it is made from it again each time the
/// player comes back.
fn forget(orders: &mut BTreeMap<u64, Order>, live: impl Fn(u64) -> bool) {
    while orders.len() > MOST_ORDERS {
        let idle = orders.iter().filter(|(k, _)| !live(**k));
        let Some(oldest) = idle.min_by_key(|(_, o)| o.used).map(|(k, _)| *k) else { return };
        orders.remove(&oldest);
    }
}

/// Why the look `key` can't be made, once that is known.
pub(crate) fn failed(key: u64) -> Option<Failed> {
    shop().as_ref()?.orders.get(&key)?.failed.clone()
}

pub(crate) enum Step {
    /// Not yet: ask again next frame.
    Wait,
    /// The number of this request, and what CREATE_PED takes the look by. To
    /// be followed by [`worn_by`], [`not_found`], or [`refused`] if the game
    /// made nobody.
    Ready(u64, [u32; 3]),
    Failed(&'static str),
}

/// One step towards the look `key` on `model`, for a person at `at`.
pub(crate) fn step(m: &Mod, model: u64, key: u64, at: Vector3) -> Step {
    with_shop(|shop| shop.step(m, model, key, at))
}

impl Shop {
    /// Why no other look may be made now for someone at `at`.
    fn full(&self, at: [f32; 3]) -> Option<&'static str> {
        let near = |l: &&Look| l.at.iter().zip(at).map(|(a, b)| (a - b).powi(2)).sum::<f32>().sqrt() <= SAME_SPOT;
        if self.looks.iter().filter(|l| l.open > 0).filter(near).count() >= MOST_OPEN_HERE {
            Some("too many others never came here")
        } else if self.in_use() >= MOST_LOOKS {
            Some("all the looks the game has room for are held for people there or still to come: no other is made until one goes back")
        } else {
            None
        }
    }

    /// The room taken in the game: a look for each ped there in it, or one.
    fn in_use(&self) -> usize {
        self.looks.iter().map(|l| l.peds.len().max(1)).sum()
    }

    /// A look like this one whose ped never came, for another try: its number,
    /// and the look's name.
    fn again(&mut self, model: u64, key: u64, at: [f32; 3]) -> Option<(u64, [u32; 3])> {
        let i = self.looks.iter().position(|l| l.open > 0 && (l.key, l.model) == (key, model))?;
        let name = self.looks[i].made.name;
        let request = self.ask(name);
        let look = &mut self.looks[i];
        look.at = at;
        look.open += 1;
        Some((request, name))
    }

    fn ask(&mut self, name: [u32; 3]) -> u64 {
        self.requests += 1;
        self.asking = Some([name[0], name[1]]);
        self.requests
    }

    fn step(&mut self, m: &Mod, model: u64, key: u64, at: Vector3) -> Step {
        let place = [at.x, at.y, at.z];
        let full = self.full(place);
        if let Some((request, name)) = self.again(model, key, place) {
            m.log(&format!("people: asked again in the look still waiting for its person; {}", self.held()));
            return Step::Ready(request, name);
        }
        let shop = self;
        let now = Instant::now();
        let Some(order) = shop.orders.get_mut(&key) else {
            return Step::Failed("its look was forgotten");
        };
        order.used = now;
        if let Some(f) = &order.failed {
            return Step::Failed(f.why);
        }
        if let Some(why) = full {
            return Step::Failed(why);
        }
        let since = match shop.helpers.iter_mut().find(|h| h.model == model) {
            Some(h) => {
                h.used = now;
                match h.state {
                    HelperState::Here { ped, since } if world::existence(m, ped) != Some(false) => {
                        since
                    }
                    HelperState::Here { .. } => {
                        shop.helpers.retain(|h| h.model != model);
                        return Step::Wait;
                    }
                    HelperState::Asked { .. } => return Step::Wait,
                }
            }
            None => {
                // Asked for where the person will stand, which is ground.
                let at = Vector3::new(at.x, at.y, at.z + 0.5);
                if let Some(before) = crate::pool::ped_snapshot()
                    && world::request_ped(m, model, at, 0.0)
                {
                    let before = before.into_iter().collect();
                    shop.helpers.push(Helper {
                        model,
                        used: now,
                        state: HelperState::Asked {
                            at,
                            before,
                            since: now,
                        },
                    });
                }
                return Step::Wait;
            }
        };
        let (why, unknown) = match made::make(m, &order.pieces) {
            Ok(look) => {
                let name = look.name;
                let request = shop.ask(name);
                shop.looks.push(Look { made: look, key, model, at: place, open: 1, peds: Vec::new() });
                return Step::Ready(request, name);
            }
            Err(made::NotMade::Unknown(_)) if since.elapsed() < CATALOGUE_WAIT => {
                return Step::Wait;
            }
            Err(made::NotMade::Unknown(unknown)) => {
                ("its model doesn't have all these pieces", unknown)
            }
            Err(made::NotMade::Build) => ("this build cannot make a look", Vec::new()),
            // No room, or it didn't take it this time: not for ever.
            Err(made::NotMade::Game) => return Step::Failed("the game did not take its look"),
        };
        order.failed = Some(Failed { why, unknown });
        Step::Failed(why)
    }
}

/// Whether `ped` was made by this `request`, or an earlier one for the same
/// look: it is the person asked for either way.
pub(crate) fn made_by(request: u64, ped: Guid) -> bool {
    let name = shop().as_ref().and_then(|s| s.asked(request));
    name.is_some() && crate::outfit::made_from(ped) == name
}

/// `ped` came, of this `request`: its look is kept for as long as they are there.
pub(crate) fn worn_by(request: u64, ped: Guid) {
    if let Some(shop) = shop().as_mut() {
        shop.worn_by(request, ped);
    }
}

/// Nobody looks out for the ped of this `request` any more. If it comes after
/// all, [`tick`] knows it and takes it away.
pub(crate) fn not_found(request: u64) {
    if let Some(shop) = shop().as_mut()
        && shop.asked(request).is_some()
    {
        shop.asking = None;
    }
}

/// The game made nobody for this `request`: its look goes back at once, unless
/// someone else may still come in it.
pub(crate) fn refused(m: &Mod, request: u64) {
    let look = shop().as_mut().and_then(|s| s.refused(request));
    if let Some(look) = look {
        look.release(m);
    }
}

impl Shop {
    /// The name of the look of this request, while it is the one in flight.
    fn asked(&self, request: u64) -> Option<[u32; 2]> {
        self.asking.filter(|_| request == self.requests)
    }

    fn worn_by(&mut self, request: u64, ped: Guid) {
        if let Some(name) = self.asked(request) {
            self.came(name, ped);
            self.asking = None;
        }
    }

    fn came(&mut self, name: [u32; 2], ped: Guid) {
        if let Some(l) = self.looks.iter_mut().find(|l| l.named(name)) {
            l.open = l.open.saturating_sub(1);
            l.peds.push((ped, Instant::now()));
        }
    }

    fn refused(&mut self, request: u64) -> Option<Made> {
        let name = self.asked(request)?;
        self.asking = None;
        let i = self.looks.iter().position(|l| l.named(name))?;
        self.looks[i].open -= 1;
        self.looks[i].over().then(|| self.looks.remove(i).made)
    }

    /// Of `peds`, each with the name of the look it was made from, those that
    /// came after they were given up: their looks are told, and they are put
    /// with those to take away ([`Shop::retire`]).
    fn late(&mut self, peds: impl Iterator<Item = (Guid, [u32; 2])>) -> Vec<Guid> {
        let mut late = Vec::new();
        for (ped, name) in peds {
            let waiting = |l: &Look| l.open > 0 && l.named(name) && l.peds.iter().all(|p| p.0 != ped);
            if self.asking == Some(name) || !self.looks.iter().any(waiting) {
                continue;
            }
            self.came(name, ped);
            self.retiring.push(Retiring { ped, tries: 0, next: Instant::now() });
            late.push(ped);
        }
        late
    }

    /// Asks the game to take away each that came late, until it says the ped
    /// is gone: once more after each [`world::DeleteLedger::AGAIN_AFTER`] (a
    /// second delete sooner can crash the game), [`MOST_TRIES`] times at most.
    /// Gives those still there after that, to be told. Their looks stay held
    /// for as long as they are there ([`Shop::done`]).
    fn retire(&mut self, now: Instant, there: impl Fn(Guid) -> Option<bool>, mut delete: impl FnMut(Guid)) -> Vec<Guid> {
        let mut stuck = Vec::new();
        self.retiring.retain_mut(|r| {
            if there(r.ped) == Some(false) {
                return false;
            }
            if now < r.next {
                return true;
            }
            if r.tries >= MOST_TRIES {
                stuck.push(r.ped);
                return false;
            }
            r.tries += 1;
            r.next = now + world::DeleteLedger::AGAIN_AFTER;
            delete(r.ped);
            true
        });
        stuck
    }

    /// The looks to give back now: every ped asked for in them came, and has
    /// been gone for a while. `there` is the game's answer; one that failed is
    /// not proof that they are gone, nor is one still being taken away.
    fn done(&mut self, now: Instant, there: impl Fn(Guid) -> Option<bool>) -> Vec<Made> {
        let Shop { looks, retiring, .. } = self;
        for l in looks.iter_mut() {
            l.peds.retain_mut(|(ped, seen)| {
                if there(*ped) != Some(false) || retiring.iter().any(|r| r.ped == *ped) {
                    *seen = now;
                }
                now.saturating_duration_since(*seen) <= LOOK_KEPT
            });
        }
        let (over, kept) = std::mem::take(&mut self.looks).into_iter().partition(Look::over);
        self.looks = kept;
        Vec::into_iter(over).map(|l: Look| l.made).collect()
    }
}

impl Look {
    /// Whether this is the look a ped was made from: the words of its name that
    /// are its own (the third is flags, which the game changes).
    fn named(&self, name: [u32; 2]) -> bool {
        self.made.name[..2] == name
    }

    fn over(&self) -> bool {
        self.open == 0 && self.peds.is_empty()
    }
}

/// Whether a helper is on its way: nobody else is to be asked for meanwhile,
/// as the two could not be told apart.
pub(crate) fn asking() -> bool {
    shop().as_ref().is_some_and(|s| {
        s.helpers
            .iter()
            .any(|h| matches!(h.state, HelperState::Asked { .. }))
    })
}

/// Our hidden stand-ins are not of the crowd.
pub(crate) fn is_helper(g: Guid) -> bool {
    shop().as_ref().is_some_and(|s| {
        s.helpers
            .iter()
            .any(|h| matches!(h.state, HelperState::Here { ped, .. } if ped == g))
    })
}

/// Finds the helper asked for, sends idle ones away and gives looks back.
/// `live`: whether someone placed, here or not, has the look of this key.
pub(crate) fn tick(m: &Mod, live: impl Fn(u64) -> bool) {
    match shop().as_mut() {
        Some(shop) => forget(&mut shop.orders, live),
        None => return,
    }
    with_shop(|shop| shop.tick(m));
}

impl Shop {
    fn tick(&mut self, m: &Mod) {
        let shop = self;
        for h in &mut shop.helpers {
            if let HelperState::Asked { at, before, .. } = &h.state
                && let Some(ped) = arrived(m, h.model, *at, before)
            {
                m.call(
                    n::SET_ENTITY_AS_MISSION_ENTITY,
                    &Args::new().guid(ped).bool(true).bool(true),
                );
                m.call(
                    n::SET_ENTITY_VISIBLE,
                    &Args::new().guid(ped).bool(false).bool(false),
                );
                m.call(
                    n::SET_ENTITY_COLLISION,
                    &Args::new().guid(ped).bool(false).bool(false),
                );
                m.call(n::FREEZE_ENTITY_POSITION, &Args::new().guid(ped).bool(true));
                world::set_coords_no_offset(m, ped, Vector3::new(at.x, at.y, at.z + ABOVE));
                h.state = HelperState::Here {
                    ped,
                    since: Instant::now(),
                };
            }
        }
        if shop
            .looked
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        shop.looked = Some(Instant::now());
        shop.helpers.retain(|h| match h.state {
            HelperState::Asked { since, .. } => since.elapsed() < FIND_FOR,
            HelperState::Here { ped, .. } if h.used.elapsed() > IDLE => {
                world::delete(m, ped, false);
                false
            }
            HelperState::Here { .. } => true,
        });
        if shop.looks.iter().any(|l| l.open > 0 && shop.asking.is_none_or(|n| !l.named(n))) {
            let models: HashSet<u64> = shop.looks.iter().filter(|l| l.open > 0).map(|l| l.model).collect();
            let peds = crate::pool::ped_snapshot().unwrap_or_default().into_iter();
            let peds = peds.filter(|&g| world::model_of(m, g).is_some_and(|model| models.contains(&model)));
            for _ in shop.late(peds.filter_map(|g| Some((g, crate::outfit::made_from(g)?)))) {
                m.log("people: someone made to measure came after they were given up: taken away");
            }
        }
        shop.retire_now(m);
        for look in shop.done(Instant::now(), |ped| world::existence(m, ped)) {
            look.release(m);
        }
        let now = shop.counts();
        if std::mem::replace(&mut shop.told, now) != now {
            m.log(&format!("people: {}", shop.held()));
        }
    }

    /// [`Shop::retire`] in the game.
    fn retire_now(&mut self, m: &Mod) {
        let there = |ped| world::existence(m, ped);
        for _ in self.retire(Instant::now(), there, |ped| _ = world::delete(m, ped, false)) {
            m.log(&format!(
                "people: someone made to measure who came late is still there after {MOST_TRIES} tries to take them away; their look stays held while they are"
            ));
        }
    }

    /// The looks held, and those of them still waiting for a ped.
    fn counts(&self) -> (usize, usize) {
        (self.looks.len(), self.looks.iter().filter(|l| l.open > 0).count())
    }

    fn held(&self) -> String {
        let (all, waiting) = self.counts();
        format!("{all} looks held, {waiting} waiting for their person")
    }
}

fn arrived(m: &Mod, model: u64, at: Vector3, before: &HashSet<Guid>) -> Option<Guid> {
    let near = |c: Vector3| {
        ((c.x - at.x).powi(2) + (c.y - at.y).powi(2) + (c.z - at.z).powi(2)).sqrt() <= FOUND_WITHIN
    };
    let mut new = crate::pool::ped_snapshot()?.into_iter().filter(|&g| {
        !before.contains(&g)
            && world::model_of(m, g) == Some(model)
            && game::coords(m, g).is_some_and(near)
            && m.call(
                n::DOES_ENTITY_BELONG_TO_THIS_SCRIPT,
                &Args::new().guid(g).bool(false),
            )
            .is_some_and(|r| r.bool())
            && !crate::puppets::is_puppet(g)
            && !crate::is_ours(g)
    });
    // Two that could be it: neither is touched, and it is given up on.
    let one = new.next();
    if new.next().is_some() { None } else { one }
}

/// FasterMP unloading: no turn comes after this. The people have just been sent
/// away, but that none is left to wear a look isn't known yet, and one asked
/// for may still come. A look given back under its ped can crash the game, so
/// all of them are left, as they are, to the FasterMP loaded next, with those
/// that came late and are still being taken away. If none is, they stay: that
/// costs the game some of its room, not more.
pub(crate) fn unload(m: &Mod) {
    let Some(mut shop) = shop().take() else { return };
    for h in &shop.helpers {
        if let HelperState::Here { ped, .. } = h.state {
            world::delete(m, ped, false);
        }
    }
    // A try for those that came late whose time has come (never sooner: a
    // second delete too soon can crash the game); the rest go on after.
    shop.retire_now(m);
    if let Some(text) = write(&shop.looks, &shop.retiring) {
        // SAFETY: Windows keeps its own lock on the environment.
        unsafe { std::env::set_var(LEFT, text) };
    }
}

/// Takes over the looks the FasterMP before this one left, once, before anyone
/// is asked for. Those it asked for and that come now are taken away, and the
/// looks go back as ever ([`tick`]).
pub(crate) fn adopt(m: &Mod) {
    let Ok(text) = std::env::var(LEFT) else { return };
    // SAFETY: as in `unload`. Gone at once: nobody gives a look back twice.
    unsafe { std::env::remove_var(LEFT) };
    let Some((looks, retiring)) = read(&text) else {
        m.log("people: the looks left at the last unload could not be read; they stay with the game");
        return;
    };
    m.log(&format!(
        "people: {} looks of before the update taken over, and {} people still to take away",
        looks.len(),
        retiring.len()
    ));
    with_shop(|shop| {
        shop.looks.extend(looks);
        shop.retiring.extend(retiring);
    });
}

/// What one FasterMP leaves the next in this process. Windows takes 32,767
/// characters; [`MOST_LOOKS`] keeps it to two thirds of that, with as many
/// being taken away.
const LEFT: &str = "SIXM_PEOPLES_LOOKS";
/// The way it is written: another one is not read.
const WRITTEN: &str = "4";

/// A line for each look, in hex: its four words, its key, model and place, how
/// many are still to come, and the peds that came. Then one for each that came
/// late and is being taken away: `r`, the ped, its tries, and the milliseconds
/// before it may be asked again.
fn write(looks: &[Look], retiring: &[Retiring]) -> Option<String> {
    if looks.is_empty() && retiring.is_empty() {
        return None;
    }
    let mut out = WRITTEN.to_owned();
    for l in looks {
        let words = l.made.words().map(u64::from);
        let at = l.at.map(|v| u64::from(v.to_bits()));
        let peds = l.peds.iter().flat_map(|(g, _)| [g.low, g.high]);
        let all = words.into_iter().chain([l.key, l.model]).chain(at).chain([u64::from(l.open)]).chain(peds);
        out.push(';');
        out.push_str(&all.map(|v| format!("{v:x}")).collect::<Vec<_>>().join(" "));
    }
    let now = Instant::now();
    for r in retiring {
        let wait = r.next.saturating_duration_since(now).as_millis();
        out.push_str(&format!(";r {:x} {:x} {:x} {wait:x}", r.ped.low, r.ped.high, r.tries));
    }
    Some(out)
}

/// What [`write`] wrote; none if any of it isn't. The times begin again: when
/// anyone was last seen isn't known.
fn read(text: &str) -> Option<(Vec<Look>, Vec<Retiring>)> {
    let mut lines = text.split(';');
    if lines.next() != Some(WRITTEN) {
        return None;
    }
    let now = Instant::now();
    let hex = |line: &str| -> Option<Vec<u64>> { line.split(' ').map(|w| u64::from_str_radix(w, 16).ok()).collect() };
    let (retiring, looks): (Vec<&str>, Vec<&str>) = lines.partition(|l| l.starts_with("r "));
    let retiring = retiring
        .into_iter()
        .map(|line| {
            let &[low, high, tries, wait] = hex(&line[2..])?.as_slice() else { return None };
            let tries = u32::try_from(tries).ok().filter(|&t| t <= MOST_TRIES)?;
            let wait = Duration::from_millis(wait);
            (wait <= world::DeleteLedger::AGAIN_AFTER).then(|| Retiring { ped: Guid { low, high }, tries, next: now + wait })
        })
        .collect::<Option<Vec<_>>>()?;
    let looks = looks
        .into_iter()
        .map(|line| {
            let all = hex(line)?;
            let (&[a, b, c, d, key, model, x, y, z, open], peds) = all.split_first_chunk()?;
            let small = |v: u64| u32::try_from(v).ok();
            let (peds, rest) = peds.as_chunks::<2>();
            Some(Look {
                made: Made::from_words([small(a)?, small(b)?, small(c)?, small(d)?])?,
                key,
                model,
                at: [small(x)?, small(y)?, small(z)?].map(f32::from_bits),
                open: small(open)?,
                peds: peds.iter().map(|&[low, high]| (Guid { low, high }, now)).collect(),
            })
            .filter(|_| rest.is_empty())
        })
        .collect::<Option<Vec<_>>>()?;
    Some((looks, retiring))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_pieces_are_the_same_look() {
        let a = order(7, vec![(1, 2), (3, 4)]);
        assert_eq!(a, order(7, vec![(1, 2), (3, 4)]));
        assert_ne!(a, order(7, vec![(1, 2), (3, 5)]));
        assert_eq!(failed(a), None);
    }

    #[test]
    fn what_one_model_lacks_says_nothing_of_another() {
        let (one, other) = (order(8, vec![(1, 2)]), order(9, vec![(1, 2)]));
        let lacks = Failed { why: "", unknown: vec![1] };
        shop().as_mut().unwrap().orders.get_mut(&one).unwrap().failed = Some(lacks.clone());
        assert_eq!(failed(one), Some(lacks));
        assert_eq!(failed(other), None);
    }

    /// A look of that number, made for the key 7, with one ped asked for in it.
    fn look(n: u32) -> Look {
        Look {
            made: Made::for_test([n, 9, 3]),
            key: 7,
            model: 5,
            at: [0.0, 0.0, 30.0],
            open: 1,
            peds: vec![],
        }
    }

    fn ped(low: u64) -> Guid {
        Guid { low, high: u64::MAX }
    }

    /// A shop that asked for a ped in this look, and gave it up.
    fn given_up(n: u32) -> Shop {
        let mut shop = Shop { looks: vec![look(n)], ..Shop::default() };
        let request = shop.ask([n, 9, 3]);
        assert_eq!(shop.asked(request), Some([n, 9]));
        shop.asking = None;
        shop
    }

    #[test]
    fn trying_again_takes_no_other_look_and_each_ped_is_waited_for() {
        let mut shop = given_up(1);
        let (mut last, start) = (0, Instant::now());
        for _ in 0..100 {
            let (request, name) = shop.again(5, 7, [0.0; 3]).expect("the look is there");
            assert_eq!((name, shop.looks.len()), ([1, 9, 3], 1));
            last = request;
            shop.asking = (request == 100).then_some([1, 9]);
        }
        assert!(shop.again(5, 8, [0.0; 3]).is_none() && shop.again(6, 7, [0.0; 3]).is_none(), "another look, another model");
        // The last one is found. 100 others may still come in that look.
        shop.asking = Some([1, 9]);
        shop.worn_by(last, ped(1));
        let much_later = start + Duration::from_secs(100_000);
        assert!(shop.done(much_later, |_| Some(false)).is_empty());
        assert_eq!((shop.looks[0].open, shop.looks[0].peds.len()), (100, 0));
    }

    #[test]
    fn one_that_comes_late_is_known_and_its_look_goes_back_once_it_is_gone() {
        let mut shop = given_up(1);
        shop.looks.push(Look { open: 0, peds: vec![(ped(2), Instant::now())], ..look(2) });
        let there = [(ped(2), [2, 9]), (ped(3), [4, 9]), (ped(1), [1, 9])];
        assert_eq!(shop.late(there.into_iter()), [ped(1)], "not the one that is wanted, nor one that isn't ours");
        assert!(shop.late(there.into_iter()).is_empty(), "each is told once");
        let now = Instant::now();
        assert!(shop.done(now + LOOK_KEPT * 2, |_| Some(true)).is_empty());
        assert!(shop.done(now + LOOK_KEPT * 4, |_| None).is_empty(), "a read that failed says nothing");
        assert!(shop.done(now + LOOK_KEPT * 4, |_| Some(false)).is_empty(), "still being taken away");
        assert!(shop.retire(now + LOOK_KEPT * 4, |_| Some(false), |_| ()).is_empty());
        assert!(shop.done(now + LOOK_KEPT * 5, |_| Some(false)).is_empty(), "gone, but not for long");
        let back = shop.done(now + LOOK_KEPT * 6, |g| Some(g == ped(2)));
        assert_eq!(back.iter().map(|l| l.name[0]).collect::<Vec<_>>(), [1]);
        assert_eq!(shop.looks.len(), 1);
    }

    #[test]
    fn the_one_looked_out_for_is_left_to_who_asked_for_it() {
        let mut shop = Shop { looks: vec![look(1)], ..Shop::default() };
        let request = shop.ask([1, 9, 3]);
        assert!(shop.late([(ped(1), [1, 9])].into_iter()).is_empty());
        shop.worn_by(request, ped(1));
        assert_eq!((shop.looks[0].open, shop.looks[0].peds[0].0, shop.asking), (0, ped(1), None));
    }

    #[test]
    fn a_refused_request_gives_its_look_back_unless_another_may_wear_it() {
        let mut shop = Shop { looks: vec![look(1)], ..Shop::default() };
        let request = shop.ask([1, 9, 3]);
        assert_eq!(shop.refused(request).map(|l| l.name[0]), Some(1));
        let mut shop = given_up(1);
        let (request, _) = shop.again(5, 7, [0.0; 3]).unwrap();
        assert!(shop.refused(request).is_none());
        assert_eq!((shop.looks[0].open, shop.asking), (1, None));
    }

    #[test]
    fn those_who_never_came_hold_back_their_own_spot_only() {
        let here = [0.0, 0.0, 30.0];
        let mut shop = Shop { looks: (1..MOST_OPEN_HERE as u32).map(look).collect(), ..Shop::default() };
        assert_eq!(shop.full(here), None);
        shop.looks.push(look(50));
        assert!(shop.full(here).is_some());
        assert_eq!(shop.full([10.0, 0.0, 30.0]), None, "the rest of the world goes on");
        // One of them came after all.
        shop.late([(ped(1), [50, 9])].into_iter());
        assert_eq!(shop.full(here), None);
        // In all, what the game has room for.
        shop.looks = (1..MOST_LOOKS as u32).map(|n| Look { open: 0, peds: vec![(ped(1), Instant::now())], ..look(n) }).collect();
        assert_eq!(shop.full(here), None);
        shop.looks[0].peds.push((ped(2), Instant::now()));
        assert!(shop.full(here).is_some());
    }

    #[test]
    fn one_that_came_late_is_asked_to_go_until_it_is_gone_and_its_look_is_held_till_then() {
        let wait = world::DeleteLedger::AGAIN_AFTER;
        let mut shop = given_up(1);
        assert_eq!(shop.late([(ped(1), [1, 9])].into_iter()), [ped(1)]);
        let start = Instant::now() + LOOK_KEPT;
        let mut asked = Vec::new();
        assert!(shop.retire(start, |_| Some(true), |g| asked.push(g)).is_empty());
        assert!(shop.retire(start + wait / 2, |_| Some(true), |g| asked.push(g)).is_empty());
        assert_eq!(asked, [ped(1)], "not asked twice within the game's wait");
        // Even a read that says gone is no reason to give its look back while
        // it is still being taken away.
        assert!(shop.done(start + LOOK_KEPT * 3, |_| Some(false)).is_empty());
        // Still there after every try: told, and its look held.
        let mut stuck = Vec::new();
        for i in 1..=MOST_TRIES {
            stuck = shop.retire(start + wait * i, |_| Some(true), |g| asked.push(g));
        }
        assert_eq!((asked.len() as u32, stuck), (MOST_TRIES, vec![ped(1)]));
        assert!(shop.retiring.is_empty());
        let later = start + wait * (MOST_TRIES + 1);
        assert!(shop.done(later, |_| Some(true)).is_empty());
        assert!(shop.done(later + LOOK_KEPT * 2, |_| None).is_empty());
        // Gone at last.
        assert!(shop.done(later + LOOK_KEPT * 3, |_| Some(false)).is_empty());
        assert_eq!(shop.done(later + LOOK_KEPT * 5, |_| Some(false)).len(), 1);
    }

    #[test]
    fn once_gone_it_is_asked_no_more() {
        let mut shop = given_up(1);
        shop.late([(ped(1), [1, 9])].into_iter());
        let (now, mut asked) = (Instant::now(), 0);
        shop.retire(now, |_| Some(true), |_| asked += 1);
        shop.retire(now + world::DeleteLedger::AGAIN_AFTER * 2, |_| Some(false), |_| asked += 1);
        assert_eq!((asked, shop.retiring.len()), (1, 0));
    }

    #[test]
    fn with_no_room_left_a_look_still_awaited_is_never_given_back_and_new_ones_are_refused() {
        // Spread over the world: no spot is full, the game is.
        let spread = |n: u32| Look { at: [n as f32 * 10.0, 0.0, 30.0], ..look(n) };
        let mut shop = Shop { looks: (1..=MOST_LOOKS as u32).map(spread).collect(), ..Shop::default() };
        let elsewhere = [-50.0, 0.0, 30.0];
        assert!(shop.full(elsewhere).is_some_and(|why| why.contains("no other is made")));
        // However long they wait, none goes back while its ped may come.
        let much_later = Instant::now() + Duration::from_secs(100_000);
        assert!(shop.done(much_later, |_| Some(false)).is_empty());
        assert!(shop.full(elsewhere).is_some());
        // Room comes back only once a request is accounted for: its ped came
        // and is gone.
        assert_eq!(shop.late([(ped(1), [3, 9])].into_iter()), [ped(1)]);
        let now = Instant::now();
        assert!(shop.retire(now, |_| Some(false), |_| ()).is_empty());
        assert!(shop.done(now, |_| Some(false)).is_empty());
        assert_eq!(shop.done(now + LOOK_KEPT * 2, |_| Some(false)).iter().map(|l| l.name[0]).collect::<Vec<_>>(), [3]);
        assert_eq!(shop.full(elsewhere), None);
    }

    #[test]
    fn those_being_taken_away_are_handed_on_with_their_tries_and_wait() {
        let wait = world::DeleteLedger::AGAIN_AFTER;
        let mut shop = given_up(1);
        shop.late([(ped(1), [1, 9])].into_iter());
        let start = Instant::now();
        let mut asked = 0;
        for i in 0..2 {
            shop.retire(start + wait * i, |_| Some(true), |_| asked += 1);
        }
        assert_eq!((asked, shop.retiring[0].tries), (2, 2));
        // Unloaded right after the second try: the next FasterMP waits out
        // the rest of the game's wait, then goes on with the tries left.
        shop.retiring[0].next = Instant::now() + wait;
        let (looks, retiring) = read(&write(&shop.looks, &shop.retiring).unwrap()).unwrap();
        assert_eq!((looks.len(), looks[0].peds[0].0), (1, ped(1)));
        assert_eq!((retiring[0].ped, retiring[0].tries), (ped(1), 2));
        let mut next = Shop { looks, retiring, ..Shop::default() };
        let now = Instant::now();
        next.retire(now, |_| Some(true), |_| asked += 1);
        assert_eq!(asked, 2, "not asked again within the game's wait");
        let mut stuck = Vec::new();
        for i in 1..=MOST_TRIES {
            stuck.extend(next.retire(now + wait * i, |_| Some(true), |_| asked += 1));
        }
        assert_eq!((asked, stuck), (MOST_TRIES, vec![ped(1)]), "the tries count across the update");
        // Its look is held for as long as it is there, after the update too.
        assert!(next.done(now + wait * 20, |_| Some(true)).is_empty());
        assert_eq!(next.done(now + wait * 30, |_| Some(false)).len(), 1);
    }

    #[test]
    fn a_look_in_use_is_never_forgotten() {
        let start = Instant::now();
        let many = MOST_ORDERS as u64 * 2;
        let mut orders: BTreeMap<u64, Order> = (0..many)
            .map(|i| (i, Order { pieces: vec![], used: start + Duration::from_secs(i), failed: None }))
            .collect();
        // The three asked for longest ago are in use.
        forget(&mut orders, |k| k < 3);
        assert_eq!(orders.len(), MOST_ORDERS);
        assert!((0..3).all(|k| orders.contains_key(&k)));
        assert!(!orders.contains_key(&3) && orders.contains_key(&(many - 1)));
        // More in use than are remembered otherwise: all stay.
        let mut orders: BTreeMap<u64, Order> =
            (0..many).map(|i| (i, Order { pieces: vec![], used: start, failed: None })).collect();
        forget(&mut orders, |_| true);
        assert_eq!(orders.len() as u64, many);
    }

    #[test]
    fn no_look_is_given_back_at_unload_and_the_next_one_has_them_all() {
        let now = Instant::now();
        let left = vec![
            Look { open: 0, peds: vec![(ped(11), now), (ped(12), now)], at: [-1.5, 0.1, 30.0], ..look(1) },
            // One of these is still on its way.
            Look { open: 2, peds: vec![(ped(13), now)], key: u64::MAX, ..look(2) },
        ];
        let mut next = Shop { looks: read(&write(&left, &[]).unwrap()).unwrap().0, ..Shop::default() };
        next.looks.iter_mut().flat_map(|l| &mut l.peds).for_each(|p| p.1 = now);
        assert_eq!(next.looks, left);
        // It comes: known as before, and the same is handed on again.
        assert_eq!(next.late([(ped(14), [2, 9])].into_iter()), [ped(14)]);
        let last = read(&write(&next.looks, &[]).unwrap()).unwrap().0;
        assert_eq!((last[1].open, last[1].peds.len()), (1, 2));
    }

    #[test]
    fn all_there_may_be_is_handed_on() {
        // The longest each word can be.
        let all: Vec<Look> = (0..MOST_LOOKS)
            .map(|_| Look {
                made: Made::from_words([u32::MAX, u32::MAX, u32::MAX, 0xffff_fff3]).unwrap(),
                key: u64::MAX,
                model: u64::MAX,
                at: [f32::from_bits(u32::MAX); 3],
                open: u32::MAX,
                peds: vec![(Guid { low: u64::MAX, high: u64::MAX }, Instant::now())],
            })
            .collect();
        let retiring: Vec<Retiring> = (0..MOST_LOOKS)
            .map(|_| Retiring {
                ped: Guid { low: u64::MAX, high: u64::MAX },
                tries: MOST_TRIES,
                next: Instant::now() + world::DeleteLedger::AGAIN_AFTER,
            })
            .collect();
        let text = write(&all, &retiring).unwrap();
        // Windows takes 32,767 characters.
        assert!(text.len() < 32_767 * 3 / 4, "{}", text.len());
        let (looks, retiring) = read(&text).unwrap();
        assert_eq!((looks.len(), retiring.len()), (MOST_LOOKS, MOST_LOOKS));
    }

    #[test]
    fn what_was_left_is_read_whole_or_not_at_all() {
        assert_eq!(write(&[], &[]), None, "nothing to hand on: what is there stays");
        let good = "4;1 1 1 3 7 5 0 0 0 1 b c;r b c 2 2710";
        let (looks, retiring) = read(good).unwrap();
        assert_eq!(looks[0].peds[0].0, Guid { low: 11, high: 12 });
        assert_eq!((retiring[0].ped, retiring[0].tries), (Guid { low: 11, high: 12 }, 2));
        for bad in ["", "0", "3;1 1 1 3 7 5 0 0 0 1", "4;", "4;1 1 1 3", "4;1 1 1 3 7 5 0 0 0", "4;1 1 1 3 7 5 0 0 0 1 b", "4;1 1 1 4 7 5 0 0 0 1", "4;0 1 1 3 7 5 0 0 0 1", "4;1 1 1 3 7 5 0 0 100000000 1", "4;1 1 1 3 7 5 0 0 0 1;x", "4;1 1 1 3 7 5 0 0 0 1;r b c 2", "4;1 1 1 3 7 5 0 0 0 1;r b c 6 0", "4;1 1 1 3 7 5 0 0 0 1;r b c 2 2711", "4;1 1 1 3 7 5 0 0 0 1;r b c 2 x"] {
            assert!(read(bad).is_none(), "{bad:?}");
        }
    }
}
