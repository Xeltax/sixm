//! Looks made to measure for the people a script places (`peds.place` with
//! `pieces`): what the game needs before such a ped can be made, and what has
//! to stay for as long as one is there.
//!
//! - A look's pieces are only found while the catalogue of its model is
//!   loaded, and a ped made to measure keeps no more of it than what it wears.
//!   So an ordinary ped of the model, hidden and held, stands by while looks of
//!   that model are asked for ([`Helper`]).
//! - The game reads a look again after its ped is made, and has room for some
//!   125 of them: each is given back once its ped is gone ([`Shop::worn`]).
//! - The game doesn't say what became of a ped it was asked for: CREATE_PED
//!   gives a box that reads the same before and after the ped is made, and that
//!   is the script's, not ours to keep. So only a ped that was found and is gone
//!   again proves that nobody wears its look. A look whose ped was never found
//!   for certain is never given back ([`Shop::fresh`]), and no more people are
//!   made to measure once there are [`MOST_UNSURE`] of those: the game's other
//!   looks keep their room.
//! - That holds over an update too: FasterMP unloads without knowing that its
//!   people are gone, and one it asked for may come after it. So no look is
//!   given back then: they are left to the FasterMP loaded next ([`adopt`]).

use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use larp_mod_api::{Args, Guid, Mod, Vector3, game, natives as n};

use crate::outfit::made::{self, Made};
use crate::race_organizers::Pending;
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
/// The most looks kept whose ped was never found, and the most looks in all:
/// the game has room for some 125.
const MOST_UNSURE: usize = 32;
const MOST_LOOKS: usize = 120;
/// The most people who may be there when one is asked for: they are handed on
/// at unload ([`MOST_LEFT`]). The game's own limit was 600 where it was seen.
const MOST_BEFORE: usize = 640;
/// How near each other, seen from above, two spots are for a ped of the one to
/// be taken for the other's: twice as far as a ped is looked for. At any
/// height, as the game stands it on a ground it finds, sometimes below.
const CONFUSED_WITHIN: f32 = 3.0;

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

/// A look whose ped was asked of the game, and what that ped is found by.
struct Fresh {
    request: u64,
    look: Made,
    model: u64,
    at: [f32; 3],
}

#[derive(Default)]
struct Shop {
    orders: BTreeMap<u64, Order>,
    helpers: Vec<Helper>,
    /// Looks whose ped has been asked of the game and wasn't found yet. One
    /// is asked for at a time: all but the last are of peds that never came, or
    /// that could not be told from another. They may be worn, so they stay.
    fresh: Vec<Fresh>,
    requests: u64,
    /// Looks of peds that are here, and when each was last seen.
    worn: Vec<(Made, Guid, Instant)>,
    looked: Option<Instant>,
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
    /// The number of this request, and what CREATE_PED takes the look by. One
    /// made for this request alone: [`worn_by`] says whose it became, or
    /// [`refused`] that the game made nobody.
    Ready(u64, [u32; 3]),
    Failed(&'static str),
}

/// One step towards the look `key` on `model`, for a person at `at`, with
/// `before` people there already.
pub(crate) fn step(m: &Mod, model: u64, key: u64, at: Vector3, before: usize) -> Step {
    with_shop(|shop| shop.step(m, model, key, at, before))
}

impl Shop {
    /// Why no look may be made now, whatever it is: each one must have its
    /// room in the game, and what is left at unload must fit.
    fn full(&self, before: usize) -> Option<&'static str> {
        if self.fresh.len() >= MOST_UNSURE {
            Some("too many made to measure never came: no more until the game is started again")
        } else if self.fresh.len() + self.worn.len() >= MOST_LOOKS {
            Some("the game has no room for another look now")
        } else if before > MOST_BEFORE {
            Some("there are too many people about")
        } else {
            None
        }
    }

    fn step(&mut self, m: &Mod, model: u64, key: u64, at: Vector3, before: usize) -> Step {
        let full = self.full(before);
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
                shop.requests += 1;
                let at = [at.x, at.y, at.z];
                shop.fresh.push(Fresh { request: shop.requests, look, model, at });
                return Step::Ready(shop.requests, name);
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

/// `ped` came, of this `request`: its look is kept for as long as they are there.
pub(crate) fn worn_by(request: u64, ped: Guid) {
    if let Some(shop) = shop().as_mut() {
        shop.worn_by(request, ped);
    }
}

/// The game made nobody for this `request`: its look goes back at once.
pub(crate) fn refused(m: &Mod, request: u64) {
    let look = shop().as_mut().and_then(|s| s.claim(request));
    if let Some(look) = look {
        look.release(m);
    }
}

impl Shop {
    /// The look made for this request, and for no other that is like it.
    fn claim(&mut self, request: u64) -> Option<Made> {
        let i = self.fresh.iter().position(|f| f.request == request)?;
        Some(self.fresh.remove(i).look)
    }

    /// Where one asked for before never came, `ped` may be that one, late, and
    /// the one of this `request` still on its way: then both looks stay.
    fn worn_by(&mut self, request: u64, ped: Guid) {
        let Some(mine) = self.fresh.iter().find(|f| f.request == request) else { return };
        let near = |f: &Fresh| (f.at[0] - mine.at[0]).hypot(f.at[1] - mine.at[1]) <= CONFUSED_WITHIN;
        if self.fresh.iter().any(|f| f.request != request && f.model == mine.model && near(f)) {
            return;
        }
        if let Some(look) = self.claim(request) {
            self.worn.push((look, ped, Instant::now()));
        }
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

/// Whether a look may be given back now: its ped gone for a while.
fn over(there: Option<bool>, seen: Duration) -> bool {
    there == Some(false) && seen > LOOK_KEPT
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
        for (look, ped, seen) in std::mem::take(&mut shop.worn) {
            // A failed read is not proof that they are gone.
            let there = world::existence(m, ped);
            if over(there, seen.elapsed()) {
                look.release(m);
            } else {
                shop.worn.push((
                    look,
                    ped,
                    if there == Some(false) {
                        seen
                    } else {
                        Instant::now()
                    },
                ));
            }
        }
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
/// away, but that none is left to wear a look isn't known yet, and those in
/// `pending` are still to come. A look given back under its ped can crash the
/// game, so all of them are left, as they are, to the FasterMP loaded next.
/// If none is, they stay: that costs the game some of its room, not more.
pub(crate) fn unload(m: &Mod, pending: Vec<Pending>) {
    let Some(shop) = shop().take() else { return };
    for h in &shop.helpers {
        if let HelperState::Here { ped, .. } = h.state {
            world::delete(m, ped, false);
        }
    }
    let Some(text) = hand_on(shop.leave(pending)) else { return };
    // SAFETY: Windows keeps its own lock on the environment.
    unsafe { std::env::set_var(LEFT, text) };
}

/// Takes over the looks the FasterMP before this one left, once, before anyone
/// is asked for. Returns the people of its that may still come: whoever finds
/// them says so with [`worn_by`]. The looks of those gone go back as ever
/// ([`tick`]), the others stay.
pub(crate) fn adopt(m: &Mod) -> Vec<Pending> {
    let Ok(text) = std::env::var(LEFT) else { return Vec::new() };
    // SAFETY: as in `unload`. Gone at once: nobody gives a look back twice.
    unsafe { std::env::remove_var(LEFT) };
    let Some(left) = read(&text) else {
        m.log("people: the looks left at the last unload could not be read; they stay with the game");
        return Vec::new();
    };
    m.log(&format!("people: {} looks of before the update taken over", left.len()));
    with_shop(|shop| shop.adopt(left))
}

/// What one FasterMP leaves the next in this process, and the most of it:
/// Windows takes 32,767 characters. [`Shop::full`] keeps it under that.
const LEFT: &str = "SIXM_PEOPLES_LOOKS";
const MOST_LEFT: usize = 32_000;
/// The way it is written: another one is not read.
const WRITTEN: &str = "2";

/// A look left at unload, and whose it is.
#[derive(Debug)]
struct Left {
    look: Made,
    whose: Whose,
}

#[derive(Clone, Debug, PartialEq)]
enum Whose {
    /// On this ped, who may be there still.
    Worn(Guid),
    /// Of one the game may yet make.
    Asked(Pending),
    /// Of a request nobody looks out for any more: its model and place.
    Nobody(u64, [f32; 3]),
}

impl Shop {
    fn leave(self, mut pending: Vec<Pending>) -> Vec<Left> {
        let worn = self.worn.into_iter().map(|(look, ped, _)| Left { look, whose: Whose::Worn(ped) });
        let fresh = self.fresh.into_iter().map(|Fresh { request, look, model, at }| {
            let asked = pending.iter().position(|p| p.request == request).map(|i| pending.swap_remove(i));
            Left { look, whose: asked.map_or(Whose::Nobody(model, at), Whose::Asked) }
        });
        worn.chain(fresh).collect()
    }

    /// The times begin again: when anyone was last seen isn't known.
    fn adopt(&mut self, left: Vec<Left>) -> Vec<Pending> {
        let now = Instant::now();
        let mut pending = Vec::new();
        for Left { look, whose } in left {
            let (model, at) = match &whose {
                Whose::Worn(ped) => {
                    self.worn.push((look, *ped, now));
                    continue;
                }
                Whose::Asked(p) => (p.model, p.at),
                Whose::Nobody(model, at) => (*model, *at),
            };
            self.requests += 1;
            self.fresh.push(Fresh { request: self.requests, look, model, at });
            if let Whose::Asked(p) = whose {
                pending.push(Pending { request: self.requests, ..p });
            }
        }
        pending
    }
}

/// [`write`], in [`MOST_LEFT`] whatever there is: if it is too long, those on
/// the way are not looked out for after, and their looks stay as of any that
/// never came. No look is left out.
fn hand_on(mut left: Vec<Left>) -> Option<String> {
    let text = write(&left)?;
    if text.len() <= MOST_LEFT {
        return Some(text);
    }
    for l in &mut left {
        if let Whose::Asked(p) = &l.whose {
            l.whose = Whose::Nobody(p.model, p.at);
        }
    }
    write(&left)
}

/// A line for each look, in hex: its four words, then `w` and the ped, `n` and
/// the model and the place, or `a`, those and the people there before.
fn write(left: &[Left]) -> Option<String> {
    use std::fmt::Write;
    if left.is_empty() {
        return None;
    }
    let mut out = WRITTEN.to_owned();
    for l in left {
        let [a, b, c, d] = l.look.words();
        let _ = write!(out, ";{a:x} {b:x} {c:x} {d:x} ");
        let _ = match &l.whose {
            Whose::Worn(ped) => write!(out, "w {:x} {:x}", ped.low, ped.high),
            Whose::Nobody(model, at) => {
                let [x, y, z] = at.map(f32::to_bits);
                write!(out, "n {model:x} {x:x} {y:x} {z:x}")
            }
            Whose::Asked(p) => {
                let [x, y, z] = p.at.map(f32::to_bits);
                let _ = write!(out, "a {:x} {x:x} {y:x} {z:x}", p.model);
                p.before.iter().try_for_each(|g| write!(out, " {:x} {:x}", g.low, g.high))
            }
        };
    }
    Some(out)
}

/// What [`write`] wrote; none if any of it isn't.
fn read(text: &str) -> Option<Vec<Left>> {
    fn ped<'a>(words: &mut impl Iterator<Item = &'a str>) -> Option<Option<Guid>> {
        let Some(low) = words.next() else { return Some(None) };
        let low = u64::from_str_radix(low, 16).ok()?;
        Some(Some(Guid { low, high: u64::from_str_radix(words.next()?, 16).ok()? }))
    }
    let mut lines = text.split(';');
    if lines.next() != Some(WRITTEN) {
        return None;
    }
    lines
        .map(|line| {
            let mut words = line.split(' ');
            let mut small = || u32::from_str_radix(words.next()?, 16).ok();
            let look = Made::from_words([small()?, small()?, small()?, small()?])?;
            let whose = match words.next()? {
                "w" => Whose::Worn(ped(&mut words)??),
                kind @ ("n" | "a") => {
                    let model = u64::from_str_radix(words.next()?, 16).ok()?;
                    let mut at = [0.0; 3];
                    for v in &mut at {
                        *v = f32::from_bits(u32::from_str_radix(words.next()?, 16).ok()?);
                    }
                    if kind == "n" {
                        Whose::Nobody(model, at)
                    } else {
                        let mut before = HashSet::new();
                        while let Some(g) = ped(&mut words)? {
                            before.insert(g);
                        }
                        Whose::Asked(Pending { request: 0, model, at, before })
                    }
                }
                _ => return None,
            };
            words.next().is_none().then_some(Left { look, whose })
        })
        .collect()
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

    /// The look of a request of that number, for a person at `x`.
    fn fresh(request: u64, x: f32) -> Fresh {
        let n = request as u32;
        Fresh { request, look: Made::for_test([n, n, 3]), model: 5, at: [x, 0.0, 30.0] }
    }

    #[test]
    fn a_look_whose_ped_never_came_stays_and_so_does_one_that_may_be_the_others() {
        let ped = |low| Guid { low, high: 1 };
        let mut shop = Shop { fresh: vec![fresh(1, 0.0)], ..Shop::default() };
        // One comes where the first didn't: it may be the first, late, with
        // the second still to come. If it goes, neither look may.
        shop.fresh.push(Fresh { at: [1.0, 0.0, 80.0], ..fresh(2, 0.0) });
        shop.worn_by(2, ped(12));
        assert_eq!((shop.fresh.len(), shop.worn.len()), (2, 0), "a look that may be another's was tied to this ped");
        // Elsewhere, or of another model, there is no doubt.
        shop.fresh.push(fresh(3, 10.0));
        shop.worn_by(3, ped(13));
        shop.fresh.push(Fresh { model: 6, ..fresh(4, 0.0) });
        shop.worn_by(4, ped(14));
        assert_eq!(shop.worn.iter().map(|w| (w.0.name[0], w.1)).collect::<Vec<_>>(), [(3, ped(13)), (4, ped(14))]);
        assert_eq!(shop.fresh.iter().map(|f| f.request).collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn no_look_is_made_past_what_may_be_kept_or_handed_on() {
        let mut shop = Shop::default();
        assert_eq!(shop.full(MOST_BEFORE), None);
        assert!(shop.full(MOST_BEFORE + 1).is_some());
        shop.fresh = (1..MOST_UNSURE as u64).map(|i| fresh(i, 0.0)).collect();
        assert_eq!(shop.full(0), None);
        shop.fresh.push(fresh(99, 0.0));
        assert!(shop.full(0).is_some(), "people who never came pile up");
        shop.worn = shop.fresh.drain(..).map(|f| (f.look, Guid { low: 1, high: 1 }, Instant::now())).collect();
        assert_eq!(shop.full(0), None, "those whose ped is known don't count as such");
        while shop.worn.len() < MOST_LOOKS {
            shop.worn.push((fresh(1, 0.0).look, Guid { low: 1, high: 1 }, Instant::now()));
        }
        assert!(shop.full(0).is_some());
    }

    #[test]
    fn all_that_may_be_there_is_handed_on_and_no_look_is_ever_left_out() {
        // The longest each word can be.
        let look = || Made::from_words([u32::MAX, u32::MAX, u32::MAX, 0xffff_fff3]).unwrap();
        let at = [f32::from_bits(u32::MAX); 3];
        let before = |n| (0..n as u64).map(|i| Guid { low: u64::MAX - i, high: u64::MAX }).collect();
        let asked = |n| Left { look: look(), whose: Whose::Asked(Pending { request: 1, model: u64::MAX, at, before: before(n) }) };
        let all = |first| -> Vec<Left> {
            std::iter::once(first)
                .chain((1..MOST_LOOKS).map(|_| Left { look: look(), whose: Whose::Nobody(u64::MAX, at) }))
                .collect()
        };
        let text = write(&all(asked(MOST_BEFORE))).unwrap();
        assert!(text.len() <= MOST_LEFT, "{}", text.len());
        // Longer than that all the same: who is on the way is lost, no look is.
        let text = hand_on(all(asked(MOST_BEFORE * 2))).unwrap();
        assert!(text.len() <= MOST_LEFT, "{}", text.len());
        let mut next = Shop::default();
        assert!(next.adopt(read(&text).unwrap()).is_empty());
        assert_eq!(next.fresh.len(), MOST_LOOKS);
    }

    #[test]
    fn each_request_has_the_look_made_for_it() {
        // Two requests alike, the first of which the game refused.
        let mut shop = Shop { fresh: vec![fresh(1, 0.0), fresh(2, 0.0)], ..Shop::default() };
        assert_eq!(shop.claim(2).map(|l| l.name[0]), Some(2), "the first one alike was taken");
        assert!(shop.claim(2).is_none());
        assert_eq!(shop.claim(1).map(|l| l.name[0]), Some(1));
        assert!(shop.fresh.is_empty());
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

    /// A shop as it is at unload: one look worn, one of a person still on the
    /// way, one of a request nobody looks out for.
    fn at_unload() -> (Shop, Pending) {
        let look = |n| Made::for_test([n, n, 3]);
        let now = Instant::now();
        let ped = |low| Guid { low, high: u64::MAX };
        let shop = Shop {
            worn: vec![(look(1), ped(11), now)],
            fresh: vec![Fresh { look: look(2), ..fresh(7, 50.0) }, Fresh { look: look(3), ..fresh(8, 0.0) }],
            requests: 8,
            ..Shop::default()
        };
        let before = HashSet::from([ped(21), ped(22)]);
        (shop, Pending { request: 8, model: 0x0c61_2b03_bf8b_de40, at: [-1.5, 0.1, 30.0], before })
    }

    #[test]
    fn no_look_is_given_back_at_unload_and_the_next_one_has_them_all() {
        let (shop, coming) = at_unload();
        let text = write(&shop.leave(vec![coming.clone()])).unwrap();
        let mut next = Shop::default();
        let pending = next.adopt(read(&text).unwrap());
        // Worn still, by the same ped: given back once that is gone.
        assert_eq!(next.worn.len(), 1);
        assert_eq!((next.worn[0].0.words(), next.worn[0].1), ([1, 1, 1, 3], Guid { low: 11, high: u64::MAX }));
        // The one on the way is looked out for as before, and has its own look.
        assert_eq!(pending, [Pending { request: pending[0].request, ..coming }]);
        assert_eq!(next.claim(pending[0].request).map(|l| l.words()), Some([3, 3, 3, 3]));
        // The last stays as any look nobody came for, with where that was.
        assert_eq!(next.fresh.iter().map(|f| (f.look.words()[0], f.model, f.at)).collect::<Vec<_>>(), [(2, 5, [50.0, 0.0, 30.0])]);
        // A request of the next one's never has the number of one taken over.
        assert_eq!(next.requests, 2);
    }

    #[test]
    fn looks_taken_over_are_handed_on_again() {
        let (shop, coming) = at_unload();
        let mut next = Shop::default();
        let pending = next.adopt(shop.leave(vec![coming.clone()]));
        let mut last = Shop::default();
        let pending = last.adopt(read(&write(&next.leave(pending)).unwrap()).unwrap());
        assert_eq!((last.worn.len(), last.fresh.len()), (1, 2));
        assert_eq!(last.claim(pending[0].request).map(|l| l.name[0]), Some(3));
        assert_eq!(pending[0].before, coming.before);
    }

    #[test]
    fn what_was_left_is_read_whole_or_not_at_all() {
        assert_eq!(write(&[]), None, "nothing to hand on: what is there stays");
        let (shop, coming) = at_unload();
        let text = write(&shop.leave(vec![coming])).unwrap();
        assert!(read(&text).is_some());
        for bad in ["", "0", "1;1 1 1 3 n 5 0 0 0", "2;", "2;1 1 1 3", "2;1 1 1 3 w b", "2;1 1 1 3 w b 1 c", "2;1 1 1 3 a 5 0 0", "2;1 1 1 3 a 5 0 0 0 b", "2;1 1 1 3 n", "2;1 1 1 3 n 5 0 0 0 b", "2;1 1 1 4 n 5 0 0 0", "2;0 1 1 3 n 5 0 0 0", "2;1 1 1 3 n 5 0 0 0;x"] {
            assert!(read(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn a_look_is_kept_while_its_ped_may_be_there() {
        let long = LOOK_KEPT * 2;
        assert!(!over(Some(true), long));
        assert!(!over(None, long), "a read that failed says nothing");
        assert!(!over(Some(false), Duration::from_secs(1)));
        assert!(over(Some(false), long));
    }
}
