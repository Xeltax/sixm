//! What somebody holds in the hand (a bottle, a cup), seen by the others.
//!
//! Off unless both sides ask for it (`mod sixm held on`, the server's
//! `--held`). Our own item is read from the game and told to the server as a
//! model and the bone it hangs on. For the others' items this game makes the
//! same object and hangs it on that bone of their copy.
//!
//! CREATE_OBJECT never says what it made. So each request gets a place of its
//! own above the copy, empty before, and what is found there with that model
//! and belongs to us is the one: the rule our cars and people use too.
use larp_mod_api::{Args, Guid, Mod, Vector3, game, natives as n};
use larp_net::client::OFFER_HELD;
use larp_net::proto::{Place, Prop, Slot, SmallThing, ThingAction, ThingMotion};
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub fn enabled() -> bool { OFFER_HELD.load(Ordering::Relaxed) }

const EVERY: Duration = Duration::from_millis(100);
/// Things made at once, and how far away a holder may be (m).
const MOST: usize = 24;
/// The server scripts' props made at once, nearest first. Counted apart from
/// [`MOST`]: neither kind ever takes the other's places.
const SCRIPT_MOST: usize = 16;
const NEAR: f32 = 60.0;
/// Where a new one is made: this far above the copy, each slot apart, this
/// many slots in a line.
const ABOVE: f32 = 20.0;
const APART: f32 = 3.0;
const IN_A_LINE: usize = MOST + 1;
const LOADS_WITHIN: Duration = Duration::from_secs(10);
const FOUND_WITHIN: Duration = Duration::from_secs(12);
/// The longest side a thing in a hand may have (m): nobody sends a house.
const LONGEST: f32 = 1.5;
/// The longest side of a prop a server script hangs on someone (m): the
/// server's owner chose it, so more than a hand's, but still no house.
const SCRIPT_LONGEST: f32 = 4.0;
/// A failure that may pass (a model slow to load, a read or create the game
/// refused, one lost) is tried again after this, twice as long each time, at
/// most [`RETRIES`] times on one body.
const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRIES: u8 = 5;
/// Between two requests to the game.
const APART_IN_TIME: Duration = Duration::from_millis(250);
/// Asked to go and still there after this: said in the log and left.
const GONE_WITHIN: Duration = Duration::from_secs(60);
/// An own item counts once it was the same for this long.
const STEADY: Duration = Duration::from_millis(250);
/// Further from every bone than this, it isn't in the hand (m).
const IN_HAND: f32 = 0.35;
/// Tags of the right hand in games of this family, for `held try`.
const HAND_TAGS: [i32; 3] = [22798, 57005, 28422];
/// The server scripts' props ([`crate::attached`]) are wanted under their
/// number with this bit: apart from the server's things, a trial's (0) and a
/// clip's (`u64::MAX` has it too, but the server never counts that high).
const SCRIPT: u64 = 1 << 63;
/// Bone indexes looked up for the scripts' props, kept per body and tag.
const KEPT_BONES: usize = 128;

/// Where a thing belongs: on somebody's body, or out in the world.
#[derive(Clone, Copy, PartialEq, Debug)]
enum On { Body(Guid), World(Vector3) }

/// A thing that should be seen. The server's number stays with it from the
/// hand to the ground and into the next hand, and so does our object.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Want { id: u64, prop: Prop, on: On, away: f32 }

#[derive(Clone, Copy, PartialEq, Debug)]
enum Stage {
    Load,
    Find(Vector3),
    Hold(Guid),
    /// It didn't stay in the hand: it goes, then nothing more.
    Bad(Guid),
    /// Failed for now: tried again from the start at that moment.
    Wait(Instant),
    /// Given up: nothing more until the thing or the body changes.
    Rest(&'static str),
}

/// A server script's prop rather than a held item (see [`SCRIPT`]).
fn scripted(id: u64) -> bool { id & SCRIPT != 0 && id != u64::MAX }

/// The body a thing hangs on, if any.
fn body(on: On) -> Option<Guid> { match on { On::Body(ped) => Some(ped), On::World(_) => None } }

/// How long until a failure `why` is tried again, after `tries` earlier
/// tries; `None`: not again on this body.
fn retry_after(why: &str, tries: u8) -> Option<Duration> {
    let passes = matches!(why, "load" | "read" | "create" | "find" | "lost");
    (passes && tries < RETRIES).then(|| RETRY_FIRST * 2u32.pow(u32::from(tries)))
}

struct Row {
    want: Want,
    slot: usize,
    stage: Stage,
    since: Instant,
    again: u8,
    /// Failures tried again on this body, for [`retry_after`].
    tries: u8,
    /// The model is an object's: asked once, the answer doesn't change.
    object: bool,
    /// Since when it should go.
    leaving: Option<Instant>,
    /// Where our object was put last: a body, or a place it glides from.
    put: Option<On>,
}

/// One of our own that we let go of: the game's object, followed until it
/// rests, is picked up again or is gone.
struct Gone { id: u64, before: u64, item: Guid, model: u64, since: Instant, last: Vector3, still: u8, seq: u32, asked: Option<Instant> }

// A Drop increments once, settlement once more. Take ends this tracking
// even if another Drop has already arrived in the same snapshot.
fn same_release(before: u64, t: &SmallThing) -> bool {
    let delta = match t.place {
        Place::Attached { .. } => 0,
        Place::Loose { moving: true, .. } => 1,
        Place::Loose { moving: false, .. } => 2,
    };
    before.checked_add(delta) == Some(t.rev)
}

// Take can follow either the moving or the settled revision.
fn back_in_hand(before: u64, t: &SmallThing, me: Option<u32>) -> bool {
    matches!(t.place, Place::Attached { holder, slot: Slot::Right } if Some(holder) == me)
        && matches!(t.rev.checked_sub(before), Some(2 | 3))
}

fn publication_due(present: bool, asked: Option<Instant>, now: Instant) -> bool {
    present && asked.is_none_or(|t| now.duration_since(t) >= Duration::from_millis(500))
}


/// Our own item: what was seen last, and since when.
struct Own { item: Guid, model: u64, since: Instant, prop: Option<Prop>, at: Vector3 }

struct State { rows: Vec<Row>, gone: Vec<Gone>, frame: Option<Instant>, own: Option<Own>, asked: Option<Instant>, next: Option<Instant>, made: Option<Instant>, trial: Option<(Prop, Instant)>, bones: Vec<((Guid, u16), Option<u16>)> }
impl State { const fn new() -> Self { State { rows: Vec::new(), gone: Vec::new(), frame: None, own: None, asked: None, next: None, made: None, trial: None, bones: Vec::new() } } }

/// What a clip of ours puts in our hand (anim.play's prop), until it ends.
/// Apart from `STATE`: set from the anim tick, which runs before ours.
static GIVEN: Mutex<Option<Prop>> = Mutex::new(None);

/// Puts `prop` in our hand, or takes it away, and tells the others when held
/// items are on.
pub fn give(prop: Option<Prop>) { *GIVEN.lock().unwrap_or_else(|e| e.into_inner()) = prop; }
fn given() -> Option<Prop> { *GIVEN.lock().unwrap_or_else(|e| e.into_inner()) }

// Taken out while natives run: never a lock across one.
static STATE: Mutex<State> = Mutex::new(State::new());
fn take() -> State { std::mem::replace(&mut *STATE.lock().unwrap_or_else(|e| e.into_inner()), State::new()) }
fn put(s: State) { *STATE.lock().unwrap_or_else(|e| e.into_inner()) = s; }

pub fn command(m: &Mod, words: &[&str]) -> Result<String, String> {
    match words {
        ["on"] | ["off"] => {
            if crate::net::has_client() { return Err("Disconnect first, then switch it.".into()); }
            OFFER_HELD.store(words[0] == "on", Ordering::Relaxed);
        }
        ["inspect"] => return inspect(m).ok_or("Nothing in the hand, or it couldn't be read.".into()),
        ["try", model, rest @ ..] => {
            let model = u64::from_str_radix(model.trim_start_matches("0x"), 16).map_err(|_| "The model as hex, please.")?;
            let me = crate::things::player(m).ok_or("Not while loading or dead.")?;
            let bone = match rest {
                [] => HAND_TAGS.iter().find_map(|&t| bone_by_tag(m, me, t)).ok_or("No known hand bone; give a bone number.")?,
                [b] => b.parse().map_err(|_| "The bone as a number, please.")?,
                _ => return Err("held try <model> [bone]".into()),
            };
            let prop = Prop { model, bone, offset: None, rotation: None };
            if !prop.bounded() { return Err("Not a model and bone that can be shown.".into()); }
            let mut s = take();
            s.trial = Some((prop, Instant::now() + Duration::from_secs(20)));
            put(s);
            return Ok(format!("In your hand for 20 seconds: {model:016x} on bone {bone}"));
        }
        [] => {}
        _ => return Err("held [on|off|inspect|try <model> [bone]]".into()),
    }
    let s = take();
    let mut line = format!("held items: {}", if enabled() { "on" } else { "off" });
    if let Some(on) = crate::net::with_client(|c| c.with_view(|v| v.things_enabled)) {
        line.push_str(if on { ", the server has it on" } else { ", the server has it off" });
    }
    if let Some(p) = s.own.as_ref().and_then(|o| o.prop) {
        line.push_str(&format!("\nours: {:016x} bone {}", p.model, p.bone));
    }
    for r in &s.rows {
        line.push_str(&format!("\n{}: {:016x} bone {} {:?}", r.slot, r.want.prop.model, r.want.prop.bone, r.stage));
    }
    put(s);
    Ok(line)
}

fn bone_by_tag(m: &Mod, ped: Guid, tag: i32) -> Option<u16> {
    let i = m.call(n::GET_PED_BONE_INDEX, &Args::new().guid(ped).int(tag))?.int();
    u16::try_from(i).ok().filter(|&b| usize::from(b) < crate::pose::bone_count(ped).unwrap_or(0))
}

/// The index of the bone with tag `tag` on `ped`: `Some(None)` when it has
/// none, `None` when the game didn't say.
fn tag_bone(m: &Mod, ped: Guid, tag: u16) -> Option<Option<u16>> {
    let i = m.call(n::GET_PED_BONE_INDEX, &Args::new().guid(ped).int(i32::from(tag)))?.int();
    let count = crate::pose::bone_count(ped)?;
    Some(u16::try_from(i).ok().filter(|&b| usize::from(b) < count))
}

/// The bone `item` hangs nearest to, and how far off (m).
fn nearest_bone(m: &Mod, ped: Guid, item: Guid) -> Option<(u16, f32)> {
    let at = game::coords(m, item)?;
    let mut best: Option<(u16, f32)> = None;
    for b in 0..crate::pose::bone_count(ped)? {
        let Some(p) = m.call(n::GET_WORLD_POSITION_OF_ENTITY_BONE, &Args::new().guid(ped).int(b as i32)).map(|r| r.vector()) else { continue };
        let d = p.distance(at);
        if d.is_finite() && best.is_none_or(|(_, was)| d < was) { best = Some((b as u16, d)); }
    }
    best
}

/// What our player holds: the item in use, else the first thing carried.
/// Not the weapon (it has its own way) and not a hat that fell off.
fn in_hand(m: &Mod, ped: Guid) -> Option<(Guid, u64)> {
    let who = Args::new().guid(ped);
    let used = m.call(n::_GET_ITEM_INTERACTION_ENTITY_FROM_PED, &Args::new().guid(ped).int(0))?.guid();
    let item = if used.is_some() { used } else { m.call(n::_GET_FIRST_ENTITY_PED_IS_CARRYING, &who)?.guid() };
    if !item.is_some() || !crate::world::exists(m, item) { return None; }
    let a = Args::new().guid(item);
    if m.call(n::GET_ENTITY_TYPE, &a)?.int() != 3 || m.call(n::GET_ENTITY_ATTACHED_TO, &a)?.guid() != ped { return None; }
    if m.call(n::_GET_PED_LAST_DROPPED_HAT, &who)?.guid() == item { return None; }
    if m.call(n::GET_CURRENT_PED_WEAPON_ENTITY_INDEX, &Args::new().guid(ped).int(0)).is_some_and(|r| r.guid() == item) { return None; }
    let model = crate::world::model_of(m, item).filter(|&v| v != 0)?;
    (object_model(m, model)? && fits_a_hand(m, model)).then_some((item, model))
}

/// Not a person's and not a car's. The model may come from anybody.
/// `None`: the game didn't say.
fn object_model(m: &Mod, model: u64) -> Option<bool> {
    let one = Args::new().u64(model);
    Some(crate::world::model_validity(m, model)? && !m.call(n::IS_MODEL_A_PED, &one)?.bool() && !m.call(n::IS_MODEL_A_VEHICLE, &one)?.bool())
}

/// Small enough for a hand. The size is only known once the model is loaded.
fn fits_a_hand(m: &Mod, model: u64) -> bool {
    size(m, model).is_some_and(|(min, max)| small(min, max, LONGEST))
}

/// The model's box, as the game measures it once it is loaded.
fn size(m: &Mod, model: u64) -> Option<(Vector3, Vector3)> {
    // Room for a vector in any of the ways the game stores one.
    let (mut min, mut max) = ([0f32; 8], [0f32; 8]);
    let args = Args::new().u64(model).ptr(min.as_mut_ptr()).ptr(max.as_mut_ptr());
    let v = |a: [f32; 8]| Vector3::new(a[0], a[1], a[2]);
    m.call(n::GET_MODEL_DIMENSIONS, &args)?;
    Some((v(min), v(max)))
}

fn small(min: Vector3, max: Vector3, longest: f32) -> bool {
    let sides = [max.x - min.x, max.y - min.y, max.z - min.z];
    sides.iter().all(|s| s.is_finite() && (0.0..=longest).contains(s)) && sides.iter().any(|&s| s > 0.0)
}

/// The object with `model` at the place of a request.
fn at_spot(m: &Mod, spot: Vector3, model: u64) -> Option<Option<Guid>> {
    let args = Args::new().vector(spot).float(1.0).u64(model).bool(false).bool(false).bool(false);
    let result = m.call(n::GET_CLOSEST_OBJECT_OF_TYPE, &args)?.guid();
    Some(result.is_some().then_some(result))
}

// Two one-metre search spheres must not overlap while either request is pending.
fn spot_available(spot: Vector3, pending: &[Vector3]) -> bool {
    pending.iter().all(|p| p.distance(spot) > 2.0)
}

/// Surely the one we asked for there: ours, this model, an object, loose.
fn made_here(m: &Mod, spot: Vector3, model: u64) -> Option<Guid> {
    let g = at_spot(m, spot, model)??;
    let a = Args::new().guid(g);
    (ours(m, g, model) == Some(true) && m.call(n::GET_ENTITY_ATTACHED_TO, &a)?.guid() == Guid::NONE
        && game::coords(m, g)?.distance(spot) <= 1.0).then_some(g)
}

/// Whether `g` is still the object of ours with that model. `None`: the game
/// didn't say, which is no proof that it's gone.
fn ours(m: &Mod, g: Guid, model: u64) -> Option<bool> {
    if !crate::world::existence(m, g)? { return Some(false); }
    let a = Args::new().guid(g);
    Some(crate::world::model_of(m, g)? == model
        && m.call(n::GET_ENTITY_TYPE, &a)?.int() == 3
        && m.call(n::DOES_ENTITY_BELONG_TO_THIS_SCRIPT, &Args::new().guid(g).bool(false))?.bool())
}

fn create(m: &Mod, spot: Vector3, model: u64) -> bool {
    // Slots as title+0x4C129C0 reads them; the last is the id box's type.
    let args = Args::new().u64(model).vector(spot).bool(false).bool(false).bool(false).bool(false).bool(false)
        .int(0).u64(0).u64(crate::world::ID_BOX);
    m.call(n::CREATE_OBJECT, &args).is_some()
}

/// Slots as title+0x3C05B90 reads them: thing, holder, bone, place, turn.
fn attach(m: &Mod, g: Guid, want: &Want, ped: Guid) -> bool {
    let v = |a: Option<[f32; 3]>| a.map_or(Vector3::default(), |[x, y, z]| Vector3::new(x, y, z));
    m.call(n::SET_ENTITY_COLLISION, &Args::new().guid(g).bool(false).bool(false));
    let args = Args::new().guid(g).guid(ped).int(i32::from(want.prop.bone))
        .vector(v(want.prop.offset)).vector(v(want.prop.rotation))
        .bool(false).bool(false).bool(false).bool(false).int(2);
    m.call(n::ATTACH_ENTITY_TO_ENTITY, &args).is_some()
}

impl Row {
    fn go(&mut self, stage: Stage, now: Instant) { self.stage = stage; self.since = now; }

    fn give_up(&mut self, m: &Mod, why: &'static str, now: Instant) {
        self.fail(why, now);
        let (ev, more) = match self.stage {
            Stage::Wait(t) => ("held_wait", format!(", tried again in {} s", t.duration_since(now).as_secs())),
            _ => ("held_rest", String::new()),
        };
        // A script's prop that isn't shown is said where its author can read it.
        if scripted(self.want.id) {
            m.log(&format!("held: props: {:016x} on bone {} not shown: {why}{more}", self.want.prop.model, self.want.prop.bone));
        }
        crate::stats::event(format!("ev={ev} model={:016x} why={why}", self.want.prop.model));
    }

    /// Waits to try again after a failure that may pass, else gives up.
    fn fail(&mut self, why: &'static str, now: Instant) {
        match retry_after(why, self.tries) {
            Some(d) => { self.tries += 1; self.go(Stage::Wait(now + d), now); }
            None => self.go(Stage::Rest(why), now),
        }
    }

    /// Given up on, or waiting to be tried again, on the body `w` wants: it
    /// takes no place in [`choose`].
    fn failed(&self, w: &Want, now: Instant) -> bool {
        self.leaving.is_none() && body(self.want.on) == body(w.on)
            && match self.stage { Stage::Rest(_) => true, Stage::Wait(t) => now < t, _ => false }
    }

    /// `w` is wanted now. On another body, what failed was the old body's:
    /// a failed one starts afresh, with all its tries.
    fn renew(&mut self, w: &Want, now: Instant) {
        if body(self.want.on) == body(w.on) { return; }
        self.tries = 0;
        if matches!(self.stage, Stage::Rest(_) | Stage::Wait(_)) {
            self.again = 0;
            self.put = None;
            self.go(Stage::Load, now);
        }
    }

    /// The next step for a thing that should be seen. `make` is the one
    /// request this tick may send.
    fn step(&mut self, m: &Mod, now: Instant, make: &mut bool, pending: &mut Vec<Vector3>) {
        let model = self.want.prop.model;
        match self.stage {
            Stage::Rest(_) => {}
            Stage::Wait(at) => if now >= at { self.again = 0; self.put = None; self.go(Stage::Load, now); },
            Stage::Bad(g) => if removed(m, g, model, self.holder()) || now.duration_since(self.since) > GONE_WITHIN { self.give_up(m, "fell", now); },
            Stage::Load => {
                if now.duration_since(self.since) > LOADS_WITHIN { return self.give_up(m, "load", now); }
                if !self.object {
                    match object_model(m, model) {
                        None => return,
                        Some(false) => return self.give_up(m, "model", now),
                        Some(true) => self.object = true,
                    }
                }
                if !*make || !crate::world::load_model(m, model) { return; }
                let Some((min, max)) = size(m, model) else { return self.give_up(m, "read", now) };
                let longest = if scripted(self.want.id) {
                    // A script's: said, so its author can see what the game measured.
                    m.log(&format!("held: props: {model:016x} measures {:.2} x {:.2} x {:.2} m",
                        max.x - min.x, max.y - min.y, max.z - min.z));
                    SCRIPT_LONGEST
                } else { LONGEST };
                if !small(min, max, longest) { return self.give_up(m, "size", now); }
                let p = match self.want.on {
                    On::World(p) => p,
                    On::Body(ped) => {
                        if crate::pose::bone_count(ped).is_none_or(|c| usize::from(self.want.prop.bone) >= c) { return self.give_up(m, "bone", now); }
                        let Some(p) = game::coords(m, ped) else { return };
                        p
                    }
                };
                let (along, line) = (self.slot % IN_A_LINE, self.slot / IN_A_LINE);
                let spot = Vector3::new(p.x + APART * along as f32, p.y + APART * line as f32, p.z + ABOVE);
                // A failed lookup is not proof that the spot is empty.
                if !spot_available(spot, pending) || !matches!(at_spot(m, spot, model), Some(None)) { return; }
                *make = false;
                if create(m, spot, model) {
                    pending.push(spot);
                    self.go(Stage::Find(spot), now);
                } else { self.give_up(m, "create", now); }
            }
            Stage::Find(spot) => {
                if let Some(g) = made_here(m, spot, model) {
                    self.put = None;
                    let stage = if self.place(m, g) { Stage::Hold(g) } else { Stage::Bad(g) };
                    self.go(stage, now);
                } else if now.duration_since(self.since) > FOUND_WITHIN { self.give_up(m, "find", now); }
            }
            Stage::Hold(g) => {
                if !self.place(m, g) { return self.go(Stage::Bad(g), now); }
                if now.duration_since(self.since) < Duration::from_secs(1) { return; }
                let Some(here) = ours(m, g, model) else { return };
                let parent = m.call(n::GET_ENTITY_ATTACHED_TO, &Args::new().guid(g)).map(|r| r.guid());
                if !here {
                    self.again += 1;
                    return if self.again > 3 { self.give_up(m, "lost", now) } else { self.go(Stage::Load, now) };
                }
                let should = match self.want.on { On::Body(ped) => ped, On::World(_) => Guid::NONE };
                match parent {
                    Some(p) if p == should => {}
                    None => return,
                    // It fell off: put it there again.
                    Some(Guid::NONE) if self.again < 3 => { self.again += 1; self.put = None; }
                    // It keeps falling, or something else has it.
                    Some(_) => return self.go(Stage::Bad(g), now),
                }
                self.since = now;
            }
        }
    }

    /// The body it may hang on now: only where we put it.
    fn holder(&self) -> Guid {
        match self.put { Some(On::Body(ped)) => ped, _ => Guid::NONE }
    }

    /// Puts our object where it belongs now; false if that can't be. Touches
    /// it only while it's surely ours and nobody else has it.
    fn place(&mut self, m: &Mod, g: Guid) -> bool {
        match (self.want.on, self.put) {
            (On::Body(ped), Some(On::Body(was))) if ped == was => return true,
            // [`Row::glide`] takes it on from there, every frame.
            (On::World(_), Some(On::World(_))) => return true,
            _ => {}
        }
        match free(m, g, self.want.prop.model, self.holder()) {
            None => return true, // ask again next time
            Some(false) => return false,
            Some(true) => {}
        }
        match self.want.on {
            On::Body(ped) => {
                // The bone must be one of this body's, whichever it is now.
                let Some(bones) = crate::pose::bone_count(ped) else { return true };
                if usize::from(self.want.prop.bone) >= bones { return false; }
                if !detach(m, g) { return true; }
                self.put = Some(On::Body(ped));
                attach(m, g, &self.want, ped)
            }
            On::World(to) => {
                let from = if self.put.is_some() { game::coords(m, g) } else { None };
                if !detach(m, g) { return true; }
                m.call(n::SET_ENTITY_COLLISION, &Args::new().guid(g).bool(false).bool(false));
                let at = from.filter(|p| p.distance(to) <= 10.0).unwrap_or(to);
                self.put = Some(On::World(at));
                crate::world::set_coords_no_offset(m, g, at).is_some()
            }
        }
    }

    /// Moves a loose one towards its newest place: ten come a second.
    fn glide(&mut self, m: &Mod, dt: f32) {
        let (Stage::Hold(g), On::World(to), Some(On::World(at))) = (self.stage, self.want.on, self.put) else { return };
        if at == to || self.leaving.is_some() || free(m, g, self.want.prop.model, Guid::NONE) != Some(true) { return; }
        let next = nearer(at, to, dt);
        if crate::world::set_coords_no_offset(m, g, next).is_some() { self.put = Some(On::World(next)); }
    }

    fn gliding(&self) -> bool {
        self.leaving.is_none() && matches!(self.stage, Stage::Hold(_))
            && matches!((self.want.on, self.put), (On::World(to), Some(On::World(at))) if at != to)
    }

    /// The next step for one that should go; true once the row is done with.
    fn leave(&mut self, m: &Mod, now: Instant) -> bool {
        let model = self.want.prop.model;
        let since = *self.leaving.get_or_insert(now);
        match self.stage {
            Stage::Load | Stage::Wait(_) | Stage::Rest(_) => true,
            Stage::Hold(g) | Stage::Bad(g) => {
                if removed(m, g, model, self.holder()) { return true; }
                let late = now.duration_since(since) > GONE_WITHIN;
                if late { crate::stats::event(format!("ev=held_left model={model:016x}")); }
                late
            }
            // Asked for, so it may still come: it must not stay in the sky.
            Stage::Find(spot) => {
                if let Some(g) = made_here(m, spot, model) { self.go(Stage::Bad(g), now); return removed(m, g, model, self.holder()); }
                now.duration_since(self.since) > FOUND_WITHIN
            }
        }
    }
}

/// Asks for one of ours to go; true once it's gone. The game removes it over
/// several frames and may refuse, so it's asked again (the delete ledger
/// keeps the requests apart) until it isn't there any more.
/// One that somebody else has by now isn't touched.
fn removed(m: &Mod, g: Guid, model: u64, holder: Guid) -> bool {
    match ours(m, g, model) {
        None => return false,
        Some(false) => return true,
        Some(true) => {}
    }
    if free(m, g, model, holder) == Some(true) && detach(m, g) { crate::world::delete_object(m, g); }
    false
}

/// Whether we may touch our object: it's still ours, and on nobody or on
/// `holder`, where we put it. `None`: the game didn't say.
fn free(m: &Mod, g: Guid, model: u64, holder: Guid) -> Option<bool> {
    if !ours(m, g, model)? { return Some(false); }
    let parent = m.call(n::GET_ENTITY_ATTACHED_TO, &Args::new().guid(g))?.guid();
    Some(parent == Guid::NONE || parent == holder)
}

/// Lets go of it, if it hangs anywhere; true once it surely hangs nowhere.
fn detach(m: &Mod, g: Guid) -> bool {
    let loose = || m.call(n::GET_ENTITY_ATTACHED_TO, &Args::new().guid(g)).is_some_and(|r| r.guid() == Guid::NONE);
    if loose() { return true; }
    m.call(n::DETACH_ENTITY, &Args::new().guid(g).bool(false).bool(false));
    loose()
}

/// A step from `at` to `to`: most of the way in a tenth of a second.
fn nearer(at: Vector3, to: Vector3, dt: f32) -> Vector3 {
    let d = at.distance(to);
    if d < 0.01 || d > 10.0 { return to; }
    let k = (dt * 12.0).clamp(0.0, 1.0);
    Vector3::new(at.x + (to.x - at.x) * k, at.y + (to.y - at.y) * k, at.z + (to.z - at.z) * k)
}

/// The nearest ones within reach: at most [`MOST`] of the server's things and
/// at most [`SCRIPT_MOST`] scripts' props, each kind counted apart. One that
/// `failed` takes no place, so the next one gets it; it stays in the list so
/// what failed is remembered.
fn choose(mut all: Vec<Want>, failed: impl Fn(&Want) -> bool) -> Vec<Want> {
    all.retain(|w| w.away <= NEAR && w.prop.bounded() && w.on != On::Body(Guid::NONE));
    all.sort_by(|a, b| a.away.total_cmp(&b.away).then(a.id.cmp(&b.id)));
    let (mut things, mut props) = (0, 0);
    all.retain(|w| {
        if failed(w) { return true; }
        let (n, most) = if scripted(w.id) { (&mut props, SCRIPT_MOST) } else { (&mut things, MOST) };
        *n += 1;
        *n <= most
    });
    all
}

/// What the server should be told about our own item, if anything.
fn tell(prop: Option<Prop>, there: Option<(u64, u64, Prop)>) -> Option<ThingAction> {
    match (prop, there) {
        (Some(p), Some((_, _, q))) if p == q => None,
        // Another thing: the old one goes first, the new one next time.
        (_, Some((id, rev, _))) => Some(ThingAction::Stow { id, rev }),
        (Some(prop), None) => Some(ThingAction::Make { prop, slot: Slot::Right }),
        (None, None) => None,
    }
}

fn own(m: &Mod, me: Guid, was: Option<Own>, now: Instant, made: &[Guid]) -> Option<Own> {
    let (item, model) = in_hand(m, me)?;
    // One we made and hung there ourselves is nobody's item to tell about.
    if made.contains(&item) { return None; }
    let mut o = match was {
        Some(o) if o.item == item && o.model == model => o,
        _ => Own { item, model, since: now, prop: None, at: Vector3::default() },
    };
    if let Some(at) = game::coords(m, item) { o.at = at; }
    if o.prop.is_none() && now.duration_since(o.since) >= STEADY {
        // Once for each thing; one that hangs on no bone is looked at again.
        o.since = now;
        if let Some((bone, off)) = nearest_bone(m, me, item) {
            crate::stats::event(format!("ev=held_own model={model:016x} bone={bone} off={off:.3}"));
            if off <= IN_HAND { o.prop = Some(Prop { model, bone, offset: None, rotation: None }); }
            else { o.since = now + Duration::from_secs(2); }
        } else { o.since = now + Duration::from_secs(1); }
    }
    Some(o)
}

/// Whether the item that was in our hand is loose now: still there, and on
/// nobody. One that's used up or put away is gone instead.
fn let_go(m: &Mod, item: Guid, model: u64) -> bool {
    crate::world::existence(m, item) == Some(true) && crate::world::model_of(m, item) == Some(model)
        && m.call(n::GET_ENTITY_ATTACHED_TO, &Args::new().guid(item)).is_some_and(|r| r.guid() == Guid::NONE)
}

/// Our own things on the way to the ground. Says where they are, that they
/// rest, that we took them again, or that they're gone.
fn follow(m: &Mod, me: Guid, g: &mut Gone, there: Option<&SmallThing>, now: Instant) -> bool {
    let Some(t) = there else { return false };
    let Place::Loose { moving, .. } = t.place else {
        // Not confirmed yet. Refused, or somebody's: no longer ours to follow.
        return now.duration_since(g.since) < Duration::from_secs(2) && t.prop.model == g.model;
    };
    let (id, rev) = (t.id, t.rev);
    let may = g.asked.is_none_or(|a| now.duration_since(a) >= Duration::from_millis(500));
    let mut say = |action| if may { g.asked = Some(now); crate::net::with_client(|c| c.thing(action)); };
    let parent = match crate::world::existence(m, g.item) {
        None => return true,
        Some(false) => { say(ThingAction::Stow { id, rev }); return true; }
        Some(true) => m.call(n::GET_ENTITY_ATTACHED_TO, &Args::new().guid(g.item)).map(|r| r.guid()),
    };
    if parent == Some(me) { say(ThingAction::Take { id, rev, slot: Slot::Right }); return true; }
    let (true, Some(Guid::NONE), Some(at)) = (moving, parent, game::coords(m, g.item)) else { return true };
    g.still = if at.distance(g.last) < 0.03 { g.still + 1 } else { 0 };
    g.last = at;
    let pos = [at.x, at.y, at.z];
    if g.still >= 5 || now.duration_since(g.since) > Duration::from_secs(8) { say(ThingAction::Rest { id, rev, pos }); }
    // Also while it rests and that isn't confirmed: silence would end it.
    g.seq += 1;
    let motion = ThingMotion { id, rev, seq: g.seq, pos };
    crate::net::with_client(|c| c.thing_at(motion));
    true
}

pub fn tick(m: &Mod) {
    let now = Instant::now();
    {
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !enabled() && s.rows.is_empty() && s.trial.is_none() && given().is_none() && !crate::attached::any() { return; }
        let due = s.next.is_none_or(|t| now >= t);
        let moving = s.rows.iter().any(Row::gliding);
        if !due && !moving { s.frame = None; return; }
    }
    let mut s = take();
    let dt = s.frame.map_or(0.016, |t| now.duration_since(t).as_secs_f32()).min(0.1);
    s.frame = Some(now);
    for r in &mut s.rows { r.glide(m, dt); }
    if s.next.is_some_and(|t| now < t) { return put(s); }
    s.next = Some(now + EVERY);
    let me = crate::things::player(m);
    // All things, read in one go; nothing of ours is locked after it.
    let heard = crate::net::with_client(|c| c.with_view(|v|
        v.things_enabled.then(|| (v.id, v.things.values().copied().collect::<Vec<_>>())))).flatten();
    let mut want = Vec::new();
    // Retire old trackers before either hiding a replica or deciding to drop.
    if let Some((id, held)) = &heard {
        let mut returned = false;
        s.gone.retain(|g| {
            let Some(t) = held.iter().find(|t| t.id == g.id && t.prop.model == g.model) else { return false };
            returned |= back_in_hand(g.before, t, *id);
            same_release(g.before, t)
        });
        // Give own() its steady interval before tell() can stow the new
        // attachment. The Drop path deliberately ignores this throttle.
        if returned { s.asked = Some(now); }
    }
    if let (Some(me), Some((id, held))) = (me, &heard) {
        let at = game::coords(m, me);
        for t in held {
            let (on, there) = match t.place {
                Place::Attached { holder, .. } if Some(holder) == *id => continue,
                Place::Attached { holder, .. } => {
                    let Some(ped) = crate::puppets::ped_of(holder) else { continue };
                    (On::Body(ped), game::coords(m, ped))
                }
                // Ours lies there for real.
                Place::Loose { .. } if s.gone.iter().any(|g| g.id == t.id) => continue,
                Place::Loose { pos: [x, y, z], .. } => (On::World(Vector3::new(x, y, z)), Some(Vector3::new(x, y, z))),
            };
            let (Some(a), Some(b)) = (at, there) else { continue };
            want.push(Want { id: t.id, prop: t.prop, on, away: a.distance(b) });
        }
    }
    if let Some(me) = me { scripts_props(m, me, &mut s.bones, &mut want); }
    let same = |r: &Row, w: &Want| w.id == r.want.id && w.prop == r.want.prop;
    let mut want = choose(want, |w| s.rows.iter().any(|r| same(r, w) && r.failed(w, now)));
    s.trial = s.trial.filter(|t| now < t.1);
    let given = given();
    if let (Some(me), Some(prop)) = (me, given) {
        // Never the server's number, and apart from a trial's (0).
        want.push(Want { id: u64::MAX, prop, on: On::Body(me), away: 0.0 });
    }
    if let (Some(me), Some((prop, _))) = (me, s.trial) {
        // Id 0 is never the server's.
        want.push(Want { id: 0, prop, on: On::Body(me), away: 0.0 });
    }
    // Once one is on its way out it goes, also if it's wanted again: the game
    // may be removing it already. A new one is made after it.
    s.rows.retain_mut(|r| (r.leaving.is_none() && want.iter().any(|w| same(r, w))) || !r.leave(m, now));
    for &w in &want {
        if s.rows.iter().any(|r| same(r, &w)) { continue; }
        // Failed ones keep theirs too, so there may be more rows than places.
        let slot = (0..).find(|i| s.rows.iter().all(|r| r.slot != *i)).unwrap_or_default();
        s.rows.push(Row { want: w, slot, stage: Stage::Load, since: now, again: 0, tries: 0, object: false, leaving: None, put: None });
    }
    let mut pending: Vec<_> = s.rows.iter().filter_map(|r| match r.stage {
        Stage::Find(spot) => Some(spot),
        _ => None,
    }).collect();
    let may = s.made.is_none_or(|t| now.duration_since(t) >= APART_IN_TIME);
    let mut make = may;
    for r in &mut s.rows {
        if r.leaving.is_some() { continue; }
        if let Some(w) = want.iter().find(|w| same(r, w)) {
            r.renew(w, now);
            r.want = *w;
            r.step(m, now, &mut make, &mut pending);
        }
    }
    if may && !make { s.made = Some(now); }

    // Our own.
    let had = s.own.take();
    if let Some((id, held)) = heard {
        let there = held.iter().find(|t| id.is_some_and(|me| t.place == (Place::Attached { holder: me, slot: Slot::Right })));
        // Let go of what the server has in our hand?
        let was = had.as_ref().filter(|o| o.prop.is_some()).map(|o| (o.item, o.model, o.at));
        let made: Vec<Guid> = s.rows.iter().filter_map(|r| match r.stage { Stage::Hold(g) | Stage::Bad(g) => Some(g), _ => None }).collect();
        s.own = me.and_then(|me| own(m, me, had, now, &made));
        if let (Some((item, model, at)), Some(t)) = (was, there)
            && me.is_some() && s.own.as_ref().is_none_or(|o| o.item != item) && t.prop.model == model
            && at != Vector3::default() && s.gone.iter().all(|g| g.id != t.id) && let_go(m, item, model) {
            s.gone.push(Gone { id: t.id, before: t.rev, item, model, since: now, last: at, still: 0, seq: 0, asked: None });
            let action = ThingAction::Drop { id: t.id, rev: t.rev, pos: [at.x, at.y, at.z] };
            crate::net::with_client(|c| c.thing(action));
        }
        match me {
            Some(me) => s.gone.retain_mut(|g| follow(m, me, g, held.iter().find(|t| t.id == g.id), now)),
            // Dead or loading: the server ends the flight by itself.
            None => s.gone.retain(|g| held.iter().any(|t| t.id == g.id)),
        }
        // One on its way out of or back into the hand is told by `follow`.
        let busy = |id: u64| s.gone.iter().any(|g| g.id == id);
        let again = s.own.as_ref().is_some_and(|o| s.gone.iter().any(|g| g.item == o.item));
        let there = there.filter(|t| !busy(t.id)).map(|t| (t.id, t.rev, t.prop));
        if !again && publication_due(me.is_some(), s.asked, now)
            && let Some(action) = tell(given.or(s.own.as_ref().and_then(|o| o.prop)), there) {
            crate::net::with_client(|c| c.thing(action));
            s.asked = Some(now);
        }
    }
    else { s.gone.clear(); }
    // A command while this ran can't be: both are on the game's thread.
    put(s);
}

/// The server scripts' props near us, on their holders' copies or on us (`me`).
fn scripts_props(m: &Mod, me: Guid, bones: &mut Vec<((Guid, u16), Option<u16>)>, want: &mut Vec<Want>) {
    let all = crate::attached::all();
    if all.is_empty() { return; }
    let mine = crate::net::with_client(|c| c.with_view(|v| v.id)).flatten();
    let Some(at) = game::coords(m, me) else { return };
    for (id, h) in all {
        let ped = if Some(h.holder) == mine { Some(me) } else { crate::puppets::ped_of(h.holder) };
        let Some(ped) = ped else { continue };
        let Some(away) = game::coords(m, ped).map(|p| at.distance(p)).filter(|d| *d <= NEAR) else { continue };
        let bone = match bones.iter().find(|(k, _)| *k == (ped, h.tag)) {
            Some((_, b)) => *b,
            None => {
                // Each body's own skeleton says where the tag is; asked once
                // it answers.
                let Some(b) = tag_bone(m, ped, h.tag) else { continue };
                m.log(&format!("held: props: bone tag {} is index {}", h.tag, b.map_or(-1, i32::from)));
                if bones.len() >= KEPT_BONES { bones.clear(); }
                bones.push(((ped, h.tag), b));
                b
            }
        };
        let Some(bone) = bone else { continue };
        let prop = Prop { model: h.model, bone, offset: Some(h.offset), rotation: Some(h.rotation) };
        want.push(Want { id: SCRIPT | id, prop, on: On::Body(ped), away });
    }
}

/// The mod goes: what we made goes with it. One asked for in the last moment
/// and not there yet can't be found any more.
pub fn stop(m: &Mod) {
    let mut s = take();
    let now = Instant::now();
    for r in &mut s.rows { r.leave(m, now); }
}

fn inspect(m:&Mod)->Option<String> {
    let ped=crate::things::player(m)?;
    let who=Args::new().guid(ped);
    let g=m.call(n::_GET_ITEM_INTERACTION_ENTITY_FROM_PED,&who.int(0))?.guid();
    let g=if g.is_some() {g} else {
        m.call(n::_GET_FIRST_ENTITY_PED_IS_CARRYING,&Args::new().guid(ped))?.guid()
    };
    if !g.is_some() || !crate::world::exists(m,g) {return None}
    let hat=m.call(n::_GET_PED_LAST_DROPPED_HAT,&Args::new().guid(ped))?.guid();
    let a=Args::new().guid(g);
    let model=crate::world::model_of(m,g).filter(|v|*v!=0)?;
    let valid=crate::world::model_validity(m,model)?;
    let entity=m.call(n::GET_ENTITY_TYPE,&a)?.0[0];
    let attached=m.call(n::GET_ENTITY_ATTACHED_TO,&a)?.guid();
    let ours=m.call(n::DOES_ENTITY_BELONG_TO_THIS_SCRIPT,&a.bool(false))?.bool();
    if crate::world::model_of(m,g)!=Some(model) {return None}
    Some(format!("model={model:016x} valid={valid} entity_type={entity} ours={ours} on_player={} last_hat={} {}",attached==ped,g==hat,
        nearest_bone(m,ped,g).map_or("bone unknown".into(),|(b,d)|format!("bone={b} distance={d:.3}"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Prop = Prop { model: 7, bone: 3, offset: None, rotation: None };
    fn want(id: u64, away: f32) -> Want { Want { id, prop: A, on: On::Body(Guid { low: id + 1, high: 1 }), away } }

    #[test]
    fn release_ends_at_take_even_if_the_next_drop_is_already_visible() {
        let held = Place::Attached { holder: 1, slot: Slot::Right };
        let loose = |moving| Place::Loose { pos: [0.0; 3], moving, seq: 0 };
        let ours = |rev, place| same_release(4, &SmallThing { id: 1, rev, prop: A, place });
        assert!(ours(4, held));
        assert!(ours(5, loose(true)));
        assert!(ours(6, loose(false)));
        assert!(!ours(6, held));
        assert!(!ours(7, loose(true)));
        assert!(!ours(8, loose(false)));
        let back = |rev, place, me| back_in_hand(4, &SmallThing { id: 1, rev, prop: A, place }, me);
        assert!(back(6, held, Some(1)));
        assert!(back(7, held, Some(1)));
        assert!(!back(6, held, Some(2)));
        assert!(!back(6, loose(false), Some(1)));
        assert!(!back(4, held, Some(1)));
        let now = Instant::now();
        let asked = back(6, held, Some(1)).then_some(now);
        assert!(!publication_due(true, asked, now));
        assert!(!publication_due(true, asked, now + STEADY));
        assert!(publication_due(true, asked, now + Duration::from_millis(500)));
        assert!(!publication_due(false, None, now));
    }

    #[test]
    fn the_nearest_are_shown_and_not_too_many() {
        let all = (0..40).map(|i| want(i, 59.0 - i as f32)).chain([want(90, 61.0), want(91, f32::NAN)]).collect();
        let got = choose(all, |_| false);
        assert_eq!(got.len(), MOST);
        assert_eq!(got[0].id, 39);
        assert!(got.iter().all(|w| w.id < 40));
        let nobody = Want { on: On::Body(Guid::NONE), ..want(1, 1.0) };
        assert!(choose(vec![nobody], |_| false).is_empty());
    }

    #[test]
    fn scripts_props_never_crowd_out_held_items() {
        // Forty props of scripts, all nearer than thirty held items.
        let props = (0..40).map(|i| want(SCRIPT | i, i as f32 * 0.1));
        let items = (1..=30).map(|i| want(i, 10.0 + i as f32));
        let got = choose(props.chain(items).collect(), |_| false);
        assert_eq!(got.iter().filter(|w| scripted(w.id)).count(), SCRIPT_MOST);
        assert_eq!(got.iter().filter(|w| !scripted(w.id)).count(), MOST);
        assert!(got.iter().filter(|w| scripted(w.id)).all(|w| w.id & !SCRIPT < SCRIPT_MOST as u64));
        // A clip's (u64::MAX) is never a script's.
        assert!(!scripted(u64::MAX) && !scripted(0) && scripted(SCRIPT | 3));
    }

    #[test]
    fn a_failed_one_gives_its_place_to_the_next() {
        let all = || (0..30).map(|i| want(i, i as f32)).chain((0..20).map(|i| want(SCRIPT | i, i as f32))).collect();
        let failed = |w: &Want| w.id == 0 || w.id == SCRIPT | 1;
        let got = choose(all(), failed);
        let ids: Vec<u64> = got.iter().map(|w| w.id).collect();
        // Kept, so what failed is remembered, but not counted.
        assert!(ids.contains(&0) && ids.contains(&(SCRIPT | 1)));
        assert_eq!(got.iter().filter(|w| !failed(w) && !scripted(w.id)).count(), MOST);
        assert_eq!(got.iter().filter(|w| !failed(w) && scripted(w.id)).count(), SCRIPT_MOST);
        assert!(ids.contains(&(MOST as u64)) && ids.contains(&(SCRIPT | SCRIPT_MOST as u64)));
        assert!(!ids.contains(&(MOST as u64 + 1)));
    }

    fn row(w: Want, now: Instant) -> Row {
        Row { want: w, slot: 0, stage: Stage::Load, since: now, again: 0, tries: 0, object: true, leaving: None, put: None }
    }

    #[test]
    fn a_failure_that_may_pass_is_tried_again_later_and_later() {
        let waits: Vec<_> = (0..=RETRIES).map(|t| retry_after("create", t)).collect();
        let s = Duration::from_secs;
        assert_eq!(waits, [Some(s(2)), Some(s(4)), Some(s(8)), Some(s(16)), Some(s(32)), None]);
        for why in ["load", "read", "find", "lost"] { assert!(retry_after(why, 0).is_some()); }
        for why in ["model", "size", "bone", "fell"] { assert_eq!(retry_after(why, 0), None); }

        let now = Instant::now();
        let w = want(SCRIPT | 4, 1.0);
        let mut r = row(w, now);
        r.fail("load", now);
        assert_eq!(r.stage, Stage::Wait(now + s(2)));
        // Waiting, it takes no place; once due it does again.
        assert!(r.failed(&w, now + s(1)));
        assert!(!r.failed(&w, now + s(2)));
        for _ in 1..RETRIES { r.fail("load", now); }
        assert_eq!(r.stage, Stage::Wait(now + s(32)));
        r.fail("load", now);
        assert_eq!(r.stage, Stage::Rest("load"));
        assert!(r.failed(&w, now + s(3600)));
        // One that can't pass rests at once.
        let mut r = row(w, now);
        r.fail("size", now);
        assert_eq!(r.stage, Stage::Rest("size"));
    }

    #[test]
    fn another_body_starts_a_failed_one_afresh() {
        let now = Instant::now();
        let w = want(5, 1.0);
        let mut r = row(w, now);
        for _ in 0..=RETRIES { r.fail("create", now); }
        r.again = 2;
        assert_eq!(r.stage, Stage::Rest("create"));
        // The same body: still given up.
        r.renew(&w, now);
        assert_eq!(r.stage, Stage::Rest("create"));
        let other = Want { on: On::Body(Guid { low: 99, high: 1 }), ..w };
        assert!(!r.failed(&other, now));
        r.renew(&other, now);
        assert_eq!((r.stage, r.tries, r.again), (Stage::Load, 0, 0));
        // Dropped to the ground counts as a change too; one shown is left as it is.
        let mut r = row(w, now);
        r.fail("bone", now);
        r.renew(&Want { on: On::World(Vector3::default()), ..w }, now);
        assert_eq!(r.stage, Stage::Load);
        let mut r = row(w, now);
        r.stage = Stage::Hold(Guid { low: 7, high: 1 });
        r.tries = 3;
        r.renew(&other, now);
        assert_eq!((r.stage, r.tries), (Stage::Hold(Guid { low: 7, high: 1 }), 0));
    }

    #[test]
    fn a_loose_one_glides_there_and_stops() {
        let to = Vector3::new(1.0, 0.0, 0.0);
        let mut at = Vector3::default();
        for _ in 0..12 { at = nearer(at, to, 0.016); }
        assert!(at.x > 0.8 && at.x < 1.0);
        for _ in 0..60 { at = nearer(at, to, 0.016); }
        assert_eq!(at, to);
        assert_eq!(nearer(Vector3::new(50.0, 0.0, 0.0), to, 0.016), to);
    }

    #[test]
    fn a_change_puts_the_old_away_first() {
        let b = Prop { model: 8, ..A };
        assert_eq!(tell(None, None), None);
        assert_eq!(tell(Some(A), None), Some(ThingAction::Make { prop: A, slot: Slot::Right }));
        assert_eq!(tell(Some(A), Some((5, 2, A))), None);
        assert_eq!(tell(Some(b), Some((5, 2, A))), Some(ThingAction::Stow { id: 5, rev: 2 }));
        assert_eq!(tell(None, Some((5, 2, A))), Some(ThingAction::Stow { id: 5, rev: 2 }));
    }

    #[test]
    fn pending_search_spheres_do_not_overlap() {
        let pending = [Vector3::new(3.0, 0.0, 20.0)];
        assert!(!spot_available(Vector3::new(3.0, 0.0, 20.0), &pending));
        assert!(!spot_available(Vector3::new(5.0, 0.0, 20.0), &pending));
        assert!(spot_available(Vector3::new(6.0, 0.0, 20.0), &pending));
    }

    #[test]
    fn only_things_for_a_hand() {
        let o = Vector3::default();
        assert!(small(Vector3::new(-0.1, -0.1, 0.0), Vector3::new(0.1, 0.1, 0.3), LONGEST));
        assert!(!small(o, Vector3::new(0.1, 0.1, 12.0), LONGEST));
        assert!(!small(o, Vector3::new(0.1, 0.1, 2.0), LONGEST));
        assert!(small(o, Vector3::new(0.1, 0.1, 2.0), SCRIPT_LONGEST));
        assert!(!small(o, o, LONGEST));
        assert!(!small(Vector3::new(1.0, 0.0, 0.0), o, LONGEST));
        assert!(!small(o, Vector3::new(f32::NAN, 0.1, 0.1), LONGEST));
    }
}
