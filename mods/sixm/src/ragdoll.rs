//! `ped.ragdoll(ms, opts?)`: a client script knocks our own player over.
//!
//! The fall is the one fights already use ([`world::trigger_nm_ragdoll`]).
//! Our state carries `flags::RAGDOLL` while we are down, and a copy of us
//! follows it (`takeoff.rs`), so nothing new is sent. This only starts one. It never ends one: the
//! game does, after the time asked for, because switching a person's ragdoll
//! off crashes the game (see `limp_guard`).
//!
//! A script may call it every frame for as long as it likes, so a call that
//! is refused costs a few reads and keeps no record and queues nothing (a fall
//! the game will not take, "no native", may already have made
//! `SET_PED_CAN_RAGDOLL(ped, 1)`, the call fights make: it only says the ped may ragdoll), and a
//! call that works is allowed once per [`GAP`]. Nothing is kept between calls (no
//! record in the game, no queue), and nothing is logged per call.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use larp_mod_api::{Guid, Mod, Vector3, game};

use crate::world;

/// The shortest and longest fall a call may ask for, in milliseconds.
pub const MIN_MS: f64 = 250.0;
pub const MAX_MS: f64 = 10_000.0;
/// The most push a call may add, in metres a second, along all three axes
/// together. A conservative safety ceiling, not a measured game limit.
pub const PUSH_LIMIT: f64 = 40.0;
/// How soon after a call that worked the next one may. Shared across resources.
pub const GAP: Duration = Duration::from_millis(500);

/// What a call asked for, once checked.
#[derive(Debug, PartialEq)]
pub struct Request {
    pub ms: i32,
    /// Metres a second, in world axes, added to the speed we have.
    pub push: Option<[f32; 3]>,
}

/// `ms` and the push (x, y and z) of a call: a whole number of milliseconds
/// from [`MIN_MS`] to [`MAX_MS`], and a push of finite numbers no longer
/// than [`PUSH_LIMIT`]. An answer that is not allowed is the error the
/// script is given.
pub fn request(
    ms: f64,
    push: Option<(Option<f64>, Option<f64>, Option<f64>)>,
) -> Result<Request, String> {
    if !ms.is_finite() || !(MIN_MS..=MAX_MS).contains(&ms) {
        return Err(format!(
            "ped.ragdoll: ms is a number from {MIN_MS} to {MAX_MS}"
        ));
    }
    let push = match push {
        None => None,
        Some((Some(x), Some(y), Some(z))) => {
            let all = [x, y, z];
            if !all.iter().all(|v| v.is_finite()) || (x * x + y * y + z * z).sqrt() > PUSH_LIMIT {
                return Err(format!(
                    "ped.ragdoll: push is x, y and z in metres a second, {PUSH_LIMIT} at most in all"
                ));
            }
            Some(all.map(|v| v as f32))
        }
        Some(_) => return Err("ped.ragdoll: push needs x, y and z".into()),
    };
    Ok(Request {
        ms: ms.round() as i32,
        push,
    })
}

/// What the game says of our player now.
#[derive(Clone, Copy, Debug, Default)]
pub struct Facts {
    /// Free roam: online and not in the story.
    pub free: bool,
    pub racing: bool,
    pub faded_in: bool,
    pub dead: bool,
    /// A resource's `health.hold` keeps us down after a death.
    pub held: bool,
    pub in_car: bool,
    /// A teleport is asked for or under way.
    pub moving: bool,
    /// Already ragdolled.
    pub down: bool,
}

/// When the last call that worked was.
#[derive(Default)]
pub struct Gate {
    last: Option<Instant>,
}

impl Gate {
    /// Why a call at `now` is not allowed, if it is not. Nothing here changes
    /// the gate: only [`Gate::took`] does, so a refused call never delays the
    /// next one. The rate comes first, because it is read with no native.
    pub fn check(&self, facts: &Facts, now: Instant) -> Result<(), &'static str> {
        if self
            .last
            .is_some_and(|at| now.saturating_duration_since(at) < GAP)
        {
            return Err("busy");
        }
        if !facts.free {
            return Err("not in free roam");
        }
        if facts.dead {
            // A hold only acts on the dead: the reason for a player kept down.
            return Err(if facts.held { "held" } else { "dead" });
        }
        if facts.in_car {
            return Err("in car");
        }
        if facts.moving {
            return Err("moving");
        }
        if facts.down {
            return Err("down");
        }
        if facts.racing {
            return Err("in race");
        }
        if !facts.faded_in {
            return Err("loading");
        }
        Ok(())
    }

    /// A call worked at `now`.
    pub fn took(&mut self, now: Instant) {
        self.last = Some(now);
    }

    /// Whether the rate alone refuses a call at `now`.
    pub fn busy(&self, now: Instant) -> bool {
        self.last
            .is_some_and(|at| now.saturating_duration_since(at) < GAP)
    }
}

static GATE: Mutex<Gate> = Mutex::new(Gate { last: None });

fn gate() -> std::sync::MutexGuard<'static, Gate> {
    GATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a call does now: knocks our player over, or says why not. The three
/// steps that touch the game's body are given in, so a test can run the call
/// (its rate, its order, its refusals) without a title image: `read_speed` is
/// the speed we have, `fall` starts the fall (true if it started), and
/// `set_speed` sets the speed after it. The script's call passes the real ones
/// ([`call_game`]).
pub fn call(
    m: &Mod,
    req: &Request,
    read_speed: impl FnOnce(Guid) -> Option<Vector3>,
    fall: impl FnOnce(Guid, i32) -> bool,
    set_speed: impl FnOnce(Guid, Vector3),
) -> Result<(), &'static str> {
    let now = Instant::now();
    // A call inside the gap reads nothing at all.
    if gate().busy(now) {
        return Err("busy");
    }
    let ped = game::player_ped(m).ok_or("no player")?;
    let facts = Facts {
        free: crate::story::free(m),
        dead: crate::combat::dead() || world::is_dead(m, ped),
        held: crate::combat::held(),
        in_car: game::in_any_vehicle(m, ped).ok_or("no native")?,
        moving: crate::tp::pending(),
        down: world::is_ragdoll(m, ped),
        racing: crate::race::current_lock().is_some(),
        faded_in: world::screen_faded_in(m),
    };
    gate().check(&facts, now)?;
    // The speed we have, read before the fall starts as fights do. A push we
    // cannot add to is no push: the call is refused, not half done.
    let speed = match req.push {
        Some(_) => Some(read_speed(ped).ok_or("no native")?),
        None => None,
    };
    if !fall(ped, req.ms) {
        return Err("no native");
    }
    gate().took(now);
    if let (Some([x, y, z]), Some(v)) = (req.push, speed) {
        // Whether this moved us is not read back: the fall is what is told.
        set_speed(ped, Vector3::new(v.x + x, v.y + y, v.z + z));
    }
    Ok(())
}

/// [`call`] with the game's own fall and speed.
pub fn call_game(m: &Mod, req: &Request) -> Result<(), &'static str> {
    call(
        m,
        req,
        |ped| world::velocity_read(m, ped),
        |ped, ms| world::trigger_nm_ragdoll(m, ped, ms, ms),
        |ped, v| {
            let _ = world::set_velocity(m, ped, v);
        },
    )
}

/// The gate as a call left it: a call worked just now, or none did.
#[cfg(test)]
pub(crate) fn set_last_for_test(worked_now: bool) {
    gate().last = worked_now.then(Instant::now);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn free() -> Facts {
        Facts {
            free: true,
            faded_in: true,
            ..Facts::default()
        }
    }

    fn push(x: f64, y: f64, z: f64) -> Option<(Option<f64>, Option<f64>, Option<f64>)> {
        Some((Some(x), Some(y), Some(z)))
    }

    #[test]
    fn a_fall_is_from_250_ms_to_10_seconds() {
        assert_eq!(request(250.0, None).unwrap().ms, 250);
        assert_eq!(request(10_000.0, None).unwrap().ms, 10_000);
        // A part of a millisecond is rounded.
        assert_eq!(request(1000.4, None).unwrap().ms, 1000);
        for bad in [
            249.9,
            0.0,
            -1.0,
            10_000.1,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert!(request(bad, None).is_err(), "{bad} was taken");
        }
    }

    #[test]
    fn a_push_is_three_finite_numbers_of_40_metres_a_second_at_most() {
        let at = |x, y, z| request(1000.0, push(x, y, z));
        assert_eq!(at(3.0, -4.0, 0.0).unwrap().push, Some([3.0, -4.0, 0.0]));
        // The limit is for the three together, not each.
        assert!(at(0.0, 0.0, 40.0).is_ok());
        assert!(at(-40.0, 0.0, 0.0).is_ok());
        assert!(at(0.0, 0.0, 40.01).is_err());
        // 25 and 25 are 35.4 in all: allowed. 30 and 30 are 42.4: not.
        assert!(at(25.0, 25.0, 0.0).is_ok());
        assert!(at(30.0, 30.0, 0.0).is_err());
        assert!(at(f64::NAN, 0.0, 0.0).is_err());
        assert!(at(0.0, f64::INFINITY, 0.0).is_err());
        assert!(at(0.0, 0.0, f64::NEG_INFINITY).is_err());
        // Overflow of the length cannot let a huge push through.
        assert!(at(1e200, 1e200, 1e200).is_err());
        // None, or all three: never some.
        assert_eq!(request(1000.0, None).unwrap().push, None);
        for some in [
            (Some(1.0), None, None),
            (None, Some(1.0), Some(1.0)),
            (Some(1.0), Some(1.0), None),
            (None, None, None),
        ] {
            assert!(request(1000.0, Some(some)).is_err());
        }
    }

    #[test]
    fn each_refusal_says_why_and_the_clear_case_goes_through() {
        let gate = Gate::default();
        let now = Instant::now();
        assert_eq!(gate.check(&free(), now), Ok(()));
        let with = |f: fn(&mut Facts)| {
            let mut facts = free();
            f(&mut facts);
            gate.check(&facts, now)
        };
        assert_eq!(gate.check(&Facts::default(), now), Err("not in free roam"));
        assert_eq!(with(|f| f.dead = true), Err("dead"));
        assert_eq!(with(|f| f.in_car = true), Err("in car"));
        assert_eq!(with(|f| f.moving = true), Err("moving"));
        assert_eq!(with(|f| f.down = true), Err("down"));
        assert_eq!(with(|f| f.racing = true), Err("in race"));
        assert_eq!(with(|f| f.faded_in = false), Err("loading"));
    }

    #[test]
    fn a_hold_is_the_reason_for_a_dead_player_it_keeps_down_and_no_other() {
        let gate = Gate::default();
        let now = Instant::now();
        let held = |dead| Facts {
            dead,
            held: true,
            ..free()
        };
        assert_eq!(gate.check(&held(true), now), Err("held"));
        // A hold with the player alive keeps nobody down: they can be knocked over.
        assert_eq!(gate.check(&held(false), now), Ok(()));
    }

    #[test]
    fn a_call_inside_the_gap_is_busy_and_one_after_it_is_not() {
        let mut gate = Gate::default();
        let t0 = Instant::now();
        assert!(!gate.busy(t0));
        gate.took(t0);
        assert_eq!(gate.check(&free(), t0), Err("busy"));
        assert_eq!(
            gate.check(&free(), t0 + GAP - Duration::from_millis(1)),
            Err("busy")
        );
        assert!(gate.busy(t0 + GAP - Duration::from_millis(1)));
        assert_eq!(gate.check(&free(), t0 + GAP), Ok(()));
        assert!(!gate.busy(t0 + GAP));
    }

    #[test]
    fn a_call_that_is_refused_does_not_delay_the_next() {
        let mut gate = Gate::default();
        let t0 = Instant::now();
        let dead = Facts {
            dead: true,
            ..free()
        };
        for i in 0..100 {
            assert_eq!(
                gate.check(&dead, t0 + Duration::from_millis(i)),
                Err("dead")
            );
        }
        // The first call that works is not made busy by the refusals before it.
        assert_eq!(gate.check(&free(), t0 + Duration::from_millis(101)), Ok(()));
        gate.took(t0 + Duration::from_millis(101));
    }

    #[test]
    fn a_script_calling_every_frame_for_hours_is_let_through_twice_a_second_at_most() {
        let mut gate = Gate::default();
        let start = Instant::now();
        let frame = Duration::from_micros(16_667);
        let hours = 3;
        let frames = hours * 3600 * 60;
        let (mut worked, mut last) = (0u32, None::<Instant>);
        for i in 0..frames {
            let now = start + frame * i;
            if gate.check(&free(), now).is_ok() {
                gate.took(now);
                worked += 1;
                if let Some(before) = last {
                    assert!(
                        now - before >= GAP,
                        "two calls {:?} apart worked",
                        now - before
                    );
                }
                last = Some(now);
            }
        }
        // One in every 30 frames at 60 a second, and not one more.
        assert_eq!(worked, frames / 30 + u32::from(frames % 30 != 0));
        assert!(worked <= hours * 3600 * 2 + 1);
    }
}
