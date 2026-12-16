//! `seat.put`: a script puts the player in a seat of a shared car.
//!
//! One request is kept at a time. It is tried a few times a second for a
//! while, only when nothing else is moving the player, and forgotten when it
//! lands, when it runs out, when its resource stops, or when a race takes over
//! the player's seat (`race.seat`): the race and a script never both move the
//! same player.

use std::time::{Duration, Instant};

use larp_mod_api::{Guid, Mod};

/// How long a request is tried for.
pub(crate) const TRY_FOR: Duration = Duration::from_secs(20);
/// The least time between two tries (and two looks at the seats).
pub(crate) const RETRY_GAP: Duration = Duration::from_millis(500);
/// After a request ends, the same one is not taken again for this long: a
/// script that asks every frame costs the game one look every few seconds.
pub(crate) const ASK_GAP: Duration = Duration::from_secs(2);
/// The last passenger seat the game has (it has 16 seats, the driver's first).
pub(crate) const LAST_SEAT: i32 = crate::world::MAX_PASSENGERS - 1;

/// Whether the player may be put in a seat now: not while a move is under
/// way (`waits`: a teleport asked for or not yet landed, which would take
/// them out of the seat again), and not twice within [`RETRY_GAP`]. The race
/// and `seat.put` both ask this, so neither moves the player mid-move.
pub(crate) fn may_try(now: Instant, tried: Option<Instant>, waits: bool) -> bool {
    !waits && tried.is_none_or(|t| now.saturating_duration_since(t) >= RETRY_GAP)
}

/// What was asked: who asked, which shared car, which seat (None: the first
/// free passenger seat).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Ask {
    owner: String,
    car: u32,
    seat: Option<i32>,
}

struct Live {
    ask: Ask,
    until: Instant,
    window: Duration,
    tried: Option<Instant>,
}

/// What a look at the car's seats found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    /// The car, the player or the seats cannot be read yet.
    NotYet,
    /// The player is in the asked seat (or any seat, when none was asked).
    InPlace,
    /// This seat is free: put the player in it.
    Free(i32),
    /// Every seat that would do holds someone else.
    Taken,
    /// The car has no such seat.
    NoSeat,
}

/// What a step decided.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Act {
    Nothing,
    /// The player is in the seat.
    Placed,
    /// Put the player in this seat now.
    Try(i32),
    /// The request ended without a seat; why.
    GaveUp(&'static str),
}

#[derive(Default)]
pub(crate) struct Put {
    live: Option<Live>,
    /// The last request that ended, and when.
    ended: Option<(Ask, Instant)>,
}

impl Put {
    /// `seat.put(car, seat)`. Err: why it was not taken. A request already
    /// kept for the same car and seat changes nothing (not its time either);
    /// a new one from the same resource replaces it, keeping the time of the
    /// last try so that changing it never makes tries faster.
    #[cfg(test)]
    pub(crate) fn ask(&mut self, owner: &str, car: u32, seat: Option<i32>, race_has: bool, now: Instant) -> Result<(), &'static str> {
        self.ask_for(owner, car, seat, race_has, now, TRY_FOR)
    }

    pub(crate) fn ask_for(
        &mut self,
        owner: &str,
        car: u32,
        seat: Option<i32>,
        race_has: bool,
        now: Instant,
        window: Duration,
    ) -> Result<(), &'static str> {
        if race_has {
            return Err("a race has the player's seat");
        }
        let same = |a: &Ask| a.owner == owner && a.car == car && a.seat == seat;
        if let Some(live) = &mut self.live {
            if live.ask.owner != owner {
                return Err("another resource is seating the player");
            }
            if same(&live.ask) {
                return Ok(());
            }
            live.ask = Ask {
                owner: owner.to_owned(),
                car,
                seat,
            };
            live.until = now + window;
            live.window = window;
            return Ok(());
        }
        if self
            .ended
            .as_ref()
            .is_some_and(|(a, t)| same(a) && now.saturating_duration_since(*t) < ASK_GAP)
        {
            return Err("that seat was asked for a moment ago; ask again in 2 s");
        }
        self.live = Some(Live {
            ask: Ask {
                owner: owner.to_owned(),
                car,
                seat,
            },
            until: now + window,
            window,
            tried: None,
        });
        Ok(())
    }

    /// `seat.put(nil)`, or the resource stopped: its request is forgotten.
    pub(crate) fn forget(&mut self, owner: &str) {
        if self.live.as_ref().is_some_and(|l| l.ask.owner == owner) {
            self.live = None;
        }
        if self.ended.as_ref().is_some_and(|(a, _)| a.owner == owner) {
            self.ended = None;
        }
    }

    /// Everything forgotten (leaving a server).
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether a request is waiting. Nothing else is read while none is.
    pub(crate) fn pending(&self) -> bool {
        self.live.is_some()
    }

    fn end(&mut self, now: Instant) {
        self.ended = self.live.take().map(|l| (l.ask, now));
    }

    /// One look at the request. `plan` reads the seats and is only called when
    /// a look is due. A race that has the player's seat takes the request
    /// away without trying it.
    pub(crate) fn step(
        &mut self,
        now: Instant,
        race_has: bool,
        waits: bool,
        plan: impl FnOnce(u32, Option<i32>) -> Plan,
    ) -> Act {
        let Some(live) = self.live.as_mut() else {
            return Act::Nothing;
        };
        if race_has {
            self.live = None;
            return Act::Nothing;
        }
        let expired = now >= live.until;
        if !expired && !may_try(now, live.tried, waits) {
            return Act::Nothing;
        }
        live.tried = Some(now);
        let found = plan(live.ask.car, live.ask.seat);
        match found {
            Plan::InPlace => {
                self.end(now);
                Act::Placed
            }
            Plan::NoSeat => {
                self.end(now);
                Act::GaveUp("the car has no such seat")
            }
            _ if expired => {
                let default = live.window == TRY_FOR;
                self.end(now);
                Act::GaveUp(if default { "it was not done within 20 s" } else { "the request timed out" })
            }
            Plan::Free(seat) => Act::Try(seat),
            Plan::NotYet | Plan::Taken => Act::Nothing,
        }
    }
}

/// Where in `car` the player `me` would sit, from who is in its seats.
fn look(m: &Mod, me: Guid, car: Guid, want: Option<i32>, claim: u32, ours: bool) -> Plan {
    use crate::world::{passenger_seats, seat_occupant};
    let passengers = passenger_seats(m, car);
    if want.is_some_and(|seat| seat >= passengers) {
        return Plan::NoSeat;
    }
    // With none asked for, the driver's seat is looked at too, only to know
    // the player is already in the car.
    let first = want.unwrap_or(-1);
    let last = if want == Some(-1) && !ours { passengers - 1 } else { want.unwrap_or(passengers - 1) };
    let seats: Vec<(i32, Option<Option<Guid>>)> = (first..=last)
        .map(|s| (s, seat_occupant(m, car, s)))
        .collect();
    plan_with_claims(me, want, &seats, claim, ours)
}

/// The plan from the seats looked at, each with who is in it (outer None:
/// unreadable). The player in any of them is in place; else the first free
/// one, which is never the driver's unless it was asked for by number.
#[cfg(test)]
fn plan_for(me: Guid, want: Option<i32>, seats: &[(i32, Option<Option<Guid>>)]) -> Plan {
    plan_with_claims(me, want, seats, 0, true)
}

fn seat_bit(seat: i32) -> u32 {
    if (-1..=LAST_SEAT).contains(&seat) { 1 << (seat + 1) } else { 0 }
}

fn plan_with_claims(me: Guid, want: Option<i32>, seats: &[(i32, Option<Option<Guid>>)], claimed: u32, ours: bool) -> Plan {
    if seats.iter().any(|(seat, who)| want.is_none_or(|n| n == *seat) && *who == Some(Some(me))) {
        return Plan::InPlace;
    }
    if let Some((seat, _)) = seats
        .iter()
        .find(|(seat, who)| {
            *who == Some(None) && want.map_or(*seat >= 0, |n| n == *seat)
                && claimed & seat_bit(*seat) == 0
                && (*seat >= 0 || ours || (claimed == 0 && seats.iter().all(|(_, occ)| *occ == Some(None))))
        })
    {
        return Plan::Free(*seat);
    }
    if seats.iter().any(|(_, who)| who.is_none()) {
        Plan::NotYet
    } else {
        Plan::Taken
    }
}

/// Looks at the request and, when it is time, puts the player in the seat.
pub(crate) fn tick(m: &Mod, put: &mut Put, view: Option<&larp_net::View>, race_has: bool) {
    if !put.pending() {
        return;
    }
    let me = larp_mod_api::game::player_ped(m);
    let waits = crate::tp::seat_waits();
    let mut seen = None;
    let act = put.step(Instant::now(), race_has, waits, |car, want| {
        let (Some(view), Some(me)) = (view, me) else { return Plan::NotYet };
        let Some((veh, _)) = crate::objects::paint_vehicle(view, car) else { return Plan::NotYet };
        use larp_net::flags;
        let mut claims = 0;
        for (&id, (state, at)) in &view.states {
            if Some(id) != view.id && at.elapsed() <= Duration::from_secs(2)
                && state.seat_parent == car && state.flags & flags::IN_VEHICLE != 0
            {
                let seat = if state.flags & flags::DRIVER != 0 { -1 } else { i32::from(state.seat) };
                claims |= seat_bit(seat);
            }
        }
        if want == Some(-1) && crate::ride::is_remotely_driven(m, view, veh, Some(car)) {
            claims |= seat_bit(-1);
        }
        let ours = view.objects.get(&car).is_some_and(|obj| Some(obj.owner) == view.id);
        seen = Some((me, veh));
        look(m, me, veh, want, claims, ours)
    });
    match act {
        Act::Nothing | Act::Placed => {}
        Act::GaveUp(why) => m.log(&format!("seat.put: {why}")),
        Act::Try(seat) => {
            if let Some((me, car)) = seen {
                crate::world::put_in(m, me, car, seat);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Guid = Guid { low: 1, high: 1 };
    const OTHER: Guid = Guid { low: 2, high: 1 };

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    /// Steps with a plan, counting how often the seats were read.
    fn look_at(
        put: &mut Put,
        now: Instant,
        race: bool,
        waits: bool,
        plan: Plan,
        reads: &mut u32,
    ) -> Act {
        put.step(now, race, waits, |_, _| {
            *reads += 1;
            plan
        })
    }

    #[test]
    fn remote_claims_reserve_locally_empty_seats_and_prevent_stealing_the_wheel() {
        let empty = [(-1, Some(None)), (0, Some(None)), (1, Some(None))];
        assert_eq!(plan_with_claims(ME, Some(-1), &empty, seat_bit(-1), true), Plan::Taken);
        assert_eq!(plan_with_claims(ME, Some(-1), &empty, seat_bit(0), false), Plan::Taken);
        assert_eq!(plan_with_claims(ME, None, &empty, seat_bit(0), false), Plan::Free(1));
        assert_eq!(plan_with_claims(ME, Some(-1), &empty, 0, false), Plan::Free(-1));
    }

    #[test]
    fn a_custom_window_does_not_renew_on_a_repeat() {
        let now = Instant::now();
        let mut p = Put::default();
        p.ask_for("a", 7, None, false, now, Duration::from_secs(2)).unwrap();
        p.ask_for("a", 7, None, false, at(now, 1000), Duration::from_secs(60)).unwrap();
        assert_eq!(p.step(at(now, 2000), false, false, |_, _| Plan::Taken), Act::GaveUp("the request timed out"));
    }

    #[test]
    fn a_try_waits_for_a_move_and_for_the_gap() {
        let now = Instant::now();
        assert!(may_try(now, None, false));
        assert!(!may_try(now, None, true), "a move under way");
        assert!(!may_try(at(now, 400), Some(now), false));
        assert!(may_try(at(now, 500), Some(now), false));
        assert!(
            !may_try(at(now, 900), Some(now), true),
            "the gap passed but a move is under way"
        );
        // A clock that ran backwards is not a reason to try again at once.
        assert!(!may_try(now, Some(at(now, 100)), false));
    }

    #[test]
    fn a_race_and_a_script_never_move_the_player_together() {
        let now = Instant::now();
        let mut put = Put::default();
        // The race has the seat: nothing is taken.
        assert_eq!(
            put.ask("taxi", 7, None, true, now),
            Err("a race has the player's seat")
        );
        assert!(!put.pending());
        // Asked first, then the race takes the seat: the request goes without a try.
        put.ask("taxi", 7, None, false, now).unwrap();
        let mut reads = 0;
        assert_eq!(
            look_at(
                &mut put,
                at(now, 10),
                true,
                false,
                Plan::Free(0),
                &mut reads
            ),
            Act::Nothing
        );
        assert_eq!(
            (put.pending(), reads),
            (false, 0),
            "dropped before the seats were read"
        );
        // The race lets go: the script may ask again.
        assert!(put.ask("taxi", 7, None, false, at(now, 20)).is_ok());
        // Two resources never seat the player together either.
        assert_eq!(
            put.ask("bus", 8, Some(1), false, at(now, 30)),
            Err("another resource is seating the player")
        );
    }

    #[test]
    fn the_same_request_asked_again_changes_nothing() {
        let now = Instant::now();
        let mut put = Put::default();
        put.ask("taxi", 7, Some(0), false, now).unwrap();
        let mut reads = 0;
        // Tried once; asking the same again does not bring the next try sooner or the end later.
        assert_eq!(
            look_at(&mut put, now, false, false, Plan::Free(0), &mut reads),
            Act::Try(0)
        );
        put.ask("taxi", 7, Some(0), false, at(now, 19_000)).unwrap();
        assert_eq!(
            look_at(
                &mut put,
                at(now, 100),
                false,
                false,
                Plan::Free(0),
                &mut reads
            ),
            Act::Nothing
        );
        assert_eq!(
            look_at(
                &mut put,
                at(now, 20_000),
                false,
                false,
                Plan::Free(0),
                &mut reads
            ),
            Act::GaveUp("it was not done within 20 s")
        );
        assert!(!put.pending());
    }

    #[test]
    fn a_new_request_keeps_the_time_of_the_last_try() {
        let now = Instant::now();
        let mut put = Put::default();
        put.ask("taxi", 7, Some(0), false, now).unwrap();
        let mut reads = 0;
        assert_eq!(
            look_at(&mut put, now, false, false, Plan::Free(0), &mut reads),
            Act::Try(0)
        );
        // Another seat asked 100 ms later is not tried before the gap is over.
        put.ask("taxi", 7, Some(1), false, at(now, 100)).unwrap();
        assert_eq!(
            look_at(
                &mut put,
                at(now, 100),
                false,
                false,
                Plan::Free(1),
                &mut reads
            ),
            Act::Nothing
        );
        assert_eq!(
            look_at(
                &mut put,
                at(now, 500),
                false,
                false,
                Plan::Free(1),
                &mut reads
            ),
            Act::Try(1)
        );
        assert_eq!(reads, 2);
    }

    #[test]
    fn a_seat_is_not_tried_during_a_move_and_the_seats_are_not_read() {
        let now = Instant::now();
        let mut put = Put::default();
        put.ask("taxi", 7, None, false, now).unwrap();
        let mut reads = 0;
        assert_eq!(
            look_at(&mut put, now, false, true, Plan::Free(0), &mut reads),
            Act::Nothing
        );
        assert_eq!(reads, 0);
        // Once the move has landed it is tried at once.
        assert_eq!(
            look_at(
                &mut put,
                at(now, 50),
                false,
                false,
                Plan::Free(0),
                &mut reads
            ),
            Act::Try(0)
        );
    }

    #[test]
    fn a_request_lands_waits_or_runs_out() {
        let now = Instant::now();
        let mut put = Put::default();
        put.ask("taxi", 7, None, false, now).unwrap();
        let mut reads = 0;
        // Nothing to try yet: the car is not here, or every seat holds someone.
        assert_eq!(
            look_at(&mut put, now, false, false, Plan::NotYet, &mut reads),
            Act::Nothing
        );
        assert_eq!(
            look_at(
                &mut put,
                at(now, 500),
                false,
                false,
                Plan::Taken,
                &mut reads
            ),
            Act::Nothing
        );
        assert!(put.pending());
        // In the seat: done.
        assert_eq!(
            look_at(
                &mut put,
                at(now, 1000),
                false,
                false,
                Plan::InPlace,
                &mut reads
            ),
            Act::Placed
        );
        assert!(!put.pending());
        // Landing on the last look still counts as landed, not as run out.
        put.ask("taxi", 7, Some(2), false, at(now, 4000)).unwrap();
        assert_eq!(
            look_at(
                &mut put,
                at(now, 24_000),
                false,
                false,
                Plan::InPlace,
                &mut reads
            ),
            Act::Placed
        );
        // A seat the car does not have ends it at once, and says so.
        put.ask("bus", 8, Some(9), false, at(now, 30_000)).unwrap();
        assert_eq!(
            look_at(
                &mut put,
                at(now, 30_000),
                false,
                false,
                Plan::NoSeat,
                &mut reads
            ),
            Act::GaveUp("the car has no such seat")
        );
        // Running out: a free seat at the last look is not tried then.
        put.ask("bus", 8, Some(1), false, at(now, 40_000)).unwrap();
        assert_eq!(
            look_at(
                &mut put,
                at(now, 60_000),
                false,
                false,
                Plan::Free(1),
                &mut reads
            ),
            Act::GaveUp("it was not done within 20 s")
        );
    }

    #[test]
    fn forgetting_is_only_the_askers_own() {
        let now = Instant::now();
        let mut put = Put::default();
        put.ask("taxi", 7, None, false, now).unwrap();
        put.forget("bus");
        assert!(put.pending());
        put.forget("taxi");
        assert!(!put.pending());
        // Forgotten, it can be asked again at once (it did not end).
        assert!(put.ask("taxi", 7, None, false, now).is_ok());
        put.clear();
        assert!(!put.pending());
    }

    #[test]
    fn asking_every_frame_for_hours_stays_cheap() {
        // 60 frames a second for 3 hours, the script asking each frame: first
        // for a seat that never frees up, then for one the player is in.
        let start = Instant::now();
        let frame = Duration::from_micros(16_667);
        let hours = Duration::from_secs(3 * 3600);
        let seconds = hours.as_secs() as u32;
        let (mut reads, mut tries, mut gave_up, mut refused) = (0u32, 0u32, 0u32, 0u32);
        let mut put = Put::default();
        let mut now = start;
        while now - start < hours {
            if put.ask("taxi", 7, Some(1), false, now).is_err() {
                refused += 1;
            }
            match look_at(&mut put, now, false, false, Plan::Free(1), &mut reads) {
                Act::Try(_) => tries += 1,
                Act::GaveUp(_) => gave_up += 1,
                _ => {}
            }
            now += frame;
        }
        // At most two tries a second; every look here is a try or an end.
        assert!(tries <= seconds * 2 + 2, "{tries} tries");
        assert_eq!(reads, tries + gave_up);
        assert!(
            u64::from(gave_up) <= hours.as_secs() / 22 + 1,
            "{gave_up} runs out, each followed by 2 s of refusals"
        );
        assert!(
            refused > 0,
            "the asks after each end were refused for a while"
        );

        // Already in the seat: one look every 2 s (the refusal gap), no try, ever.
        let (mut reads, mut tries, mut placed) = (0u32, 0u32, 0u32);
        let mut put = Put::default();
        let mut now = start;
        while now - start < hours {
            let _ = put.ask("taxi", 7, Some(1), false, now);
            match look_at(&mut put, now, false, false, Plan::InPlace, &mut reads) {
                Act::Try(_) => tries += 1,
                Act::Placed => placed += 1,
                _ => {}
            }
            now += frame;
        }
        assert_eq!(tries, 0);
        assert!(reads <= seconds / 2 + 2, "{reads} looks");
        assert_eq!(reads, placed);
    }

    #[test]
    fn a_request_just_ended_is_not_taken_again_at_once() {
        let now = Instant::now();
        let mut put = Put::default();
        let mut reads = 0;
        put.ask("taxi", 7, Some(1), false, now).unwrap();
        assert_eq!(
            look_at(&mut put, now, false, false, Plan::InPlace, &mut reads),
            Act::Placed
        );
        assert!(put.ask("taxi", 7, Some(1), false, at(now, 1999)).is_err());
        assert!(put.ask("taxi", 7, Some(1), false, at(now, 2000)).is_ok());
        // Another seat, or another car, is a new request.
        let mut put = Put::default();
        put.ask("taxi", 7, Some(1), false, now).unwrap();
        look_at(&mut put, now, false, false, Plan::InPlace, &mut reads);
        assert!(put.ask("taxi", 7, Some(2), false, at(now, 10)).is_ok());
    }

    fn who(g: Guid) -> Option<Option<Guid>> {
        Some(Some(g))
    }

    #[test]
    fn the_seat_is_chosen_from_who_sits_where() {
        let empty = Some(None);
        // One seat asked for.
        assert_eq!(plan_for(ME, Some(1), &[(1, empty)]), Plan::Free(1));
        assert_eq!(plan_for(ME, Some(1), &[(1, who(ME))]), Plan::InPlace);
        assert_eq!(
            plan_for(ME, Some(1), &[(1, who(OTHER))]),
            Plan::Taken,
            "never takes a seat from someone"
        );
        assert_eq!(
            plan_for(ME, Some(1), &[(1, None)]),
            Plan::NotYet,
            "an unreadable seat is not tried blind"
        );
        assert_eq!(
            plan_for(ME, Some(-1), &[(-1, empty)]),
            Plan::Free(-1),
            "the driver's seat, by number"
        );
        // None asked for: the first free passenger seat, never the driver's.
        assert_eq!(
            plan_for(
                ME,
                None,
                &[(-1, empty), (0, who(OTHER)), (1, empty), (2, empty)]
            ),
            Plan::Free(1)
        );
        assert_eq!(
            plan_for(ME, None, &[(-1, empty), (0, who(OTHER))]),
            Plan::Taken
        );
        // Already in the car, in any seat, even the driver's: in place.
        assert_eq!(
            plan_for(ME, None, &[(-1, who(ME)), (0, empty)]),
            Plan::InPlace
        );
        assert_eq!(
            plan_for(ME, None, &[(-1, who(OTHER)), (0, who(OTHER)), (1, who(ME))]),
            Plan::InPlace
        );
        // A seat that cannot be read holds the answer back unless another is free.
        assert_eq!(
            plan_for(ME, None, &[(-1, who(OTHER)), (0, None)]),
            Plan::NotYet
        );
        assert_eq!(
            plan_for(ME, None, &[(-1, who(OTHER)), (0, None), (1, empty)]),
            Plan::Free(1)
        );
    }
}
