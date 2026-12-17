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
/// How long a look outlives its ped, and how long one whose ped never came is
/// kept in case it still does.
const LOOK_KEPT: Duration = Duration::from_secs(10);
const UNCLAIMED: Duration = Duration::from_secs(20);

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

#[derive(Default)]
struct Shop {
    orders: BTreeMap<u64, Order>,
    helpers: Vec<Helper>,
    /// Looks whose ped has been asked of the game and isn't here yet.
    fresh: Vec<(u64, Made, Instant)>,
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
    /// What CREATE_PED takes the look by. [`worn_by`] says whose it became.
    Ready([u32; 3]),
    Failed(&'static str),
}

/// One step towards the look `key` on `model`, for a person at `at`.
pub(crate) fn step(m: &Mod, model: u64, key: u64, at: Vector3) -> Step {
    with_shop(|shop| shop.step(m, model, key, at))
}

impl Shop {
    fn step(&mut self, m: &Mod, model: u64, key: u64, at: Vector3) -> Step {
        let shop = self;
        let now = Instant::now();
        let Some(order) = shop.orders.get_mut(&key) else {
            return Step::Failed("its look was forgotten");
        };
        order.used = now;
        if let Some(f) = &order.failed {
            return Step::Failed(f.why);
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
                shop.fresh.push((key, look, now));
                return Step::Ready(name);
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

/// `ped` came, in the look `key`: it is kept for as long as they are there.
pub(crate) fn worn_by(key: u64, ped: Guid) {
    if let Some(shop) = shop().as_mut()
        && let Some(i) = shop.fresh.iter().position(|f| f.0 == key)
    {
        let (_, look, _) = shop.fresh.remove(i);
        shop.worn.push((look, ped, Instant::now()));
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
        for (key, look, since) in std::mem::take(&mut shop.fresh) {
            if since.elapsed() > UNCLAIMED {
                look.release(m)
            } else {
                shop.fresh.push((key, look, since))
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

/// Sixm unloading: no turn comes after this. The people themselves have been
/// sent away just before.
pub(crate) fn unload(m: &Mod) {
    let Some(shop) = shop().take() else { return };
    for h in shop.helpers {
        if let HelperState::Here { ped, .. } = h.state {
            world::delete(m, ped, false);
        }
    }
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
    fn a_look_is_kept_while_its_ped_may_be_there() {
        let long = LOOK_KEPT * 2;
        assert!(!over(Some(true), long));
        assert!(!over(None, long), "a read that failed says nothing");
        assert!(!over(Some(false), Duration::from_secs(1)));
        assert!(over(Some(false), long));
    }
}
