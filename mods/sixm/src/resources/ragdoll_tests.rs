//! `ped.ragdoll` for any resource, on a host that answers only the natives
//! its checks read. There is no title image here, so a call that passes every
//! check stops at the game's own code check and answers "no native": what
//! these tests show is that every refusal comes before anything is changed,
//! and which reason each gives. The fall itself is not run here.

use std::cell::RefCell;
use std::ffi::{CString, c_char, c_void};
use std::path::PathBuf;
use std::sync::MutexGuard;

use larp_mod_api::{
    Api, CommandFn, Mod, RawPad, RawRow, ScriptStartFn, TickFn, VERSION, natives as n,
};

use super::*;

/// The player's ped, as the host answers.
const ME: [u64; 2] = [10, 1];

struct Game {
    in_car: bool,
    dead: bool,
    down: bool,
    faded_in: bool,
    /// Whether the speed of the ped can be read.
    speed_reads: bool,
    /// Every native asked of the host, and the ones that change the game.
    asked: Vec<u64>,
    changes: Vec<u64>,
}

impl Default for Game {
    fn default() -> Self {
        Game {
            in_car: false,
            dead: false,
            down: false,
            faded_in: true,
            speed_reads: true,
            asked: vec![],
            changes: vec![],
        }
    }
}

thread_local! {
    static GAME: RefCell<Game> = RefCell::new(Game::default());
    static DATA: RefCell<CString> = RefCell::new(CString::default());
}

extern "C" fn invoke(hash: u64, _args: *const u64, _count: u32, out: *mut u64) -> bool {
    // SAFETY: by the ABI, room for four results.
    let out = unsafe { std::slice::from_raw_parts_mut(out, 4) };
    out.fill(0);
    GAME.with_borrow_mut(|g| {
        g.asked.push(hash);
        match hash {
            n::PLAYER_PED_ID => out[..2].copy_from_slice(&ME),
            n::IS_PED_IN_ANY_VEHICLE => out[0] = g.in_car.into(),
            n::IS_PED_DEAD_OR_DYING => out[0] = g.dead.into(),
            n::IS_PED_RAGDOLL => out[0] = g.down.into(),
            n::IS_SCREEN_FADED_IN => out[0] = g.faded_in.into(),
            n::GET_ENTITY_VELOCITY => {
                if !g.speed_reads {
                    return false;
                }
                let [x, y, z] = [1.0f32, 2.0, 3.0].map(f32::to_bits);
                (out[0], out[1]) = (u64::from(x) | u64::from(y) << 32, z.into());
            }
            n::SET_ENTITY_VELOCITY | n::SET_PED_CAN_RAGDOLL => g.changes.push(hash),
            _ => return false,
        }
        true
    })
}

extern "C" fn log(_: *const c_char, _: *const c_char) {}
extern "C" fn register(_: TickFn, _: *mut c_void) {}
extern "C" fn key(_: u32) -> bool {
    false
}
extern "C" fn exists(_: u64) -> bool {
    true
}
extern "C" fn ticks() -> u64 {
    0
}
extern "C" fn command(_: *const c_char, _: CommandFn, _: *mut c_void) {}
extern "C" fn reply(_: *const c_char) {}
extern "C" fn panel(_: u32, _: u16, _: *const RawRow, _: u32) -> bool {
    true
}
extern "C" fn hide(_: u32) {}
extern "C" fn notify(_: *const c_char, _: u32) {}
extern "C" fn toggle(_: bool) {}
extern "C" fn pad(_: *mut RawPad) -> bool {
    false
}
extern "C" fn data_dir() -> *const c_char {
    DATA.with_borrow(|d| d.as_ptr())
}
extern "C" fn seconds() -> f64 {
    0.0
}
extern "C" fn on_script_start(_: ScriptStartFn, _: *mut c_void) {}
extern "C" fn typed(_: *mut u32, _: u32) -> u32 {
    0
}
static API: Api = Api {
    size: std::mem::size_of::<Api>() as u32,
    version: VERSION,
    log,
    on_tick: register,
    invoke,
    key_pressed: key,
    key_down: key,
    native_exists: exists,
    tick_count: ticks,
    on_command: command,
    reply,
    show_panel: panel,
    hide_panel: hide,
    notify,
    capture_input: toggle,
    pad,
    pad_pressed: key,
    data_dir,
    on_unload: register,
    seconds,
    on_script_start,
    bare_content: toggle,
    want_text: toggle,
    typed,
};

/// The mode the free-roam mod notes (`<process> free` in `active.txt`), in a
/// folder of its own. `story::mode` keeps what it read in statics every such
/// test shares, so this holds their lock; the gate and any hold are put back
/// on the way in and out for the same reason.
struct Roam {
    dir: PathBuf,
    _alone: MutexGuard<'static, ()>,
}

impl Roam {
    fn new(name: &str, note: Option<&str>) -> Roam {
        let alone = crate::story::MODE_TEST
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir =
            std::env::temp_dir().join(format!("sixm-ragdoll-test-{}-{name}", std::process::id()));
        let data = dir.join("mods-data/sixm");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(dir.join("mods-data/larp_freemode")).unwrap();
        DATA.with_borrow_mut(|d| *d = CString::new(data.to_str().unwrap()).unwrap());
        if let Some(mode) = note {
            let file = dir.join("mods-data/larp_freemode/active.txt");
            std::fs::write(file, format!("{} {mode}", std::process::id())).unwrap();
        }
        crate::story::read_again();
        crate::ragdoll::set_last_for_test(false);
        Roam { dir, _alone: alone }
    }
}

impl Drop for Roam {
    fn drop(&mut self) {
        crate::combat::release_hold("jail");
        crate::ragdoll::set_last_for_test(false);
        crate::story::read_again();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn script() -> (Vm, Mod) {
    GAME.with_borrow_mut(|g| *g = Game::default());
    let m = Mod::new(&API, "ragdoll-script-test").unwrap();
    let vm = Vm::new("ragdoll", Limits::CLIENT, |_| {}).unwrap();
    ped_calls(&vm, &m).unwrap();
    (vm, m)
}

/// What a call answers: `true`, or `false` and the reason.
fn call(vm: &Vm, code: &str) -> (bool, Option<String>) {
    let said = vm
        .eval(&format!(
            "local ok, why = {code}; return {{ ok = ok, why = why }}"
        ))
        .unwrap();
    (
        said["ok"].as_bool().unwrap(),
        said["why"].as_str().map(String::from),
    )
}

fn refused(why: &str) -> (bool, Option<String>) {
    (false, Some(why.into()))
}

fn changes() -> Vec<u64> {
    GAME.with_borrow_mut(|g| std::mem::take(&mut g.changes))
}

fn asked() -> usize {
    GAME.with_borrow(|g| g.asked.len())
}

#[test]
fn a_number_or_push_that_is_not_allowed_raises_and_asks_the_game_nothing() {
    let _roam = Roam::new("args", Some("free"));
    let (vm, _m) = script();
    for code in [
        "ped.ragdoll(249)",
        "ped.ragdoll(10001)",
        "ped.ragdoll(0/0)",
        "ped.ragdoll(math.huge)",
        "ped.ragdoll(1000, {push = {x = 1, y = 2}})",
        "ped.ragdoll(1000, 5)",
        "ped.ragdoll(1000, {push = 5})",
        "ped.ragdoll(1000, {push = {x = 41, y = 0, z = 0}})",
        "ped.ragdoll(1000, {push = {x = 30, y = 30, z = 0}})",
        "ped.ragdoll(1000, {push = {x = 0/0, y = 0, z = 0}})",
        "ped.ragdoll(1000, {push = {x = 'far', y = 0, z = 0}})",
        "ped.ragdoll('soon')",
    ] {
        assert!(
            vm.eval(&format!("return pcall(function() {code} end)"))
                .unwrap()
                .as_bool()
                == Some(false),
            "{code} did not raise"
        );
    }
    assert_eq!(asked(), 0, "the game was asked before the call was checked");
}

#[test]
fn each_refusal_gives_its_reason_and_changes_nothing() {
    let _roam = Roam::new("refusals", Some("free"));
    let (vm, _m) = script();
    // Dead.
    GAME.with_borrow_mut(|g| g.dead = true);
    assert_eq!(call(&vm, "ped.ragdoll(1000)"), refused("dead"));
    // Dead, with a resource's hold keeping the player down.
    let ped = larp_mod_api::Guid {
        low: ME[0],
        high: ME[1],
    };
    crate::combat::hold_for_test("jail", ped);
    assert_eq!(call(&vm, "ped.ragdoll(1000)"), refused("held"));
    // The same hold with the player alive keeps nobody down: not "held".
    GAME.with_borrow_mut(|g| g.dead = false);
    assert_ne!(call(&vm, "ped.ragdoll(1000)"), refused("held"));
    crate::combat::release_hold("jail");
    // In a car.
    GAME.with_borrow_mut(|g| g.in_car = true);
    assert_eq!(call(&vm, "ped.ragdoll(1000)"), refused("in car"));
    // Already down.
    GAME.with_borrow_mut(|g| (g.in_car, g.down) = (false, true));
    assert_eq!(call(&vm, "ped.ragdoll(1000)"), refused("down"));
    GAME.with_borrow_mut(|g| { g.down = false; g.faded_in = false; });
    assert_eq!(call(&vm, "ped.ragdoll(1000)"), refused("loading"));
    assert!(changes().is_empty(), "a refused call changed the game");
}

#[test]
fn story_mode_and_an_unknown_mode_are_refused() {
    for (name, note) in [("story", Some("story")), ("unknown", None)] {
        let _roam = Roam::new(name, note);
        let (vm, _m) = script();
        assert_eq!(
            call(&vm, "ped.ragdoll(1000)"),
            refused("not in free roam"),
            "{name}"
        );
        assert!(changes().is_empty());
    }
}

#[test]
fn a_call_inside_the_gap_reads_nothing_and_a_refusal_is_not_a_call_that_worked() {
    let _roam = Roam::new("gap", Some("free"));
    let (vm, _m) = script();
    // A call that worked just now: the next ones are busy, with no native asked.
    crate::ragdoll::set_last_for_test(true);
    for _ in 0..1000 {
        assert_eq!(call(&vm, "ped.ragdoll(1000)"), refused("busy"));
    }
    assert_eq!(asked(), 0, "a call inside the gap asked the game");
    // Refusals do not make the next call busy: dead, then clear.
    crate::ragdoll::set_last_for_test(false);
    GAME.with_borrow_mut(|g| g.dead = true);
    for _ in 0..1000 {
        assert_eq!(call(&vm, "ped.ragdoll(1000)"), refused("dead"));
    }
    GAME.with_borrow_mut(|g| g.dead = false);
    assert_ne!(call(&vm, "ped.ragdoll(1000)"), refused("busy"));
    assert!(changes().is_empty());
}

#[test]
fn a_call_the_game_will_not_take_answers_no_native_changes_nothing_and_is_not_counted() {
    let _roam = Roam::new("title", Some("free"));
    let (vm, _m) = script();
    // Every check passes; there is no title image here to give the fall to.
    for _ in 0..3 {
        assert_eq!(call(&vm, "ped.ragdoll(1000)"), refused("no native"));
        assert_eq!(
            call(&vm, "ped.ragdoll(1000, {push = {x = 0, y = 0, z = 40}})"),
            refused("no native")
        );
    }
    assert!(
        changes().is_empty(),
        "a fall that did not start still pushed or changed the ped"
    );
}

#[test]
fn a_push_with_no_speed_to_add_it_to_answers_no_native_and_changes_nothing() {
    let _roam = Roam::new("speed", Some("free"));
    let (vm, _m) = script();
    GAME.with_borrow_mut(|g| g.speed_reads = false);
    assert_eq!(
        call(&vm, "ped.ragdoll(1000, {push = {x = 1, y = 0, z = 0}})"),
        refused("no native")
    );
    assert!(changes().is_empty());
    // (With no title image the fall itself says "no native" too, so this does
    // not show the speed is read before the fall: that is the code's order.)
    // No push: no speed is read.
    GAME.with_borrow_mut(|g| g.asked.clear());
    let _ = call(&vm, "ped.ragdoll(1000)");
    assert!(!GAME.with_borrow(|g| g.asked.contains(&n::GET_ENTITY_VELOCITY)));
}

// The tests below run the real `call` (its rate, its order, its refusals) with
// the fall and the speed steps given in, since there is no title image here.

use std::cell::Cell;

fn push_req() -> crate::ragdoll::Request {
    crate::ragdoll::request(1000.0, Some((Some(1.0), Some(0.0), Some(-2.0)))).unwrap()
}

fn plain_req() -> crate::ragdoll::Request {
    crate::ragdoll::request(1000.0, None).unwrap()
}

#[test]
fn a_real_call_that_worked_makes_the_next_one_busy_and_it_never_reaches_the_fall() {
    let _roam = Roam::new("took", Some("free"));
    let (_vm, m) = script();
    let falls = Cell::new(0u32);
    let go = || {
        crate::ragdoll::call(
            &m,
            &plain_req(),
            |_| None,
            |_, _| {
                falls.set(falls.get() + 1);
                true
            },
            |_, _| {},
        )
    };
    assert_eq!(go(), Ok(()));
    // Every frame after it, for a long time, inside the gap.
    for _ in 0..1000 {
        assert_eq!(go(), Err("busy"));
    }
    assert_eq!(falls.get(), 1, "a call inside the gap started a second fall");
}

#[test]
fn a_real_call_inside_the_gap_asks_the_game_nothing_at_all() {
    let _roam = Roam::new("took-asks", Some("free"));
    let (_vm, m) = script();
    assert_eq!(
        crate::ragdoll::call(&m, &plain_req(), |_| None, |_, _| true, |_, _| {}),
        Ok(())
    );
    GAME.with_borrow_mut(|g| g.asked.clear());
    assert_eq!(
        crate::ragdoll::call(&m, &plain_req(), |_| None, |_, _| true, |_, _| {}),
        Err("busy")
    );
    assert_eq!(asked(), 0, "a busy call asked the game");
}

#[test]
fn a_real_call_whose_fall_did_not_start_is_not_counted_and_the_next_one_may_try() {
    let _roam = Roam::new("no-fall", Some("free"));
    let (_vm, m) = script();
    let set = Cell::new(false);
    for _ in 0..5 {
        assert_eq!(
            crate::ragdoll::call(
                &m,
                &push_req(),
                |_| Some(larp_mod_api::Vector3::new(0.0, 0.0, 0.0)),
                |_, _| false,
                |_, _| set.set(true),
            ),
            Err("no native")
        );
    }
    assert!(!set.get(), "a push was set with no fall");
    // The refusals did not make the next call busy.
    assert_eq!(
        crate::ragdoll::call(&m, &plain_req(), |_| None, |_, _| true, |_, _| {}),
        Ok(())
    );
}

#[test]
fn a_real_call_reads_the_speed_before_the_fall_and_adds_the_push_after_it() {
    let _roam = Roam::new("order", Some("free"));
    let (_vm, m) = script();
    let steps = std::cell::RefCell::new(Vec::<&str>::new());
    let set_to = Cell::new(None);
    let ped = larp_mod_api::Guid {
        low: ME[0],
        high: ME[1],
    };
    let r = crate::ragdoll::call(
        &m,
        &push_req(),
        |p| {
            assert_eq!(p, ped);
            steps.borrow_mut().push("read");
            Some(larp_mod_api::Vector3::new(1.0, 2.0, 3.0))
        },
        |p, ms| {
            assert_eq!((p, ms), (ped, 1000));
            steps.borrow_mut().push("fall");
            true
        },
        |p, v| {
            assert_eq!(p, ped);
            steps.borrow_mut().push("set");
            set_to.set(Some((v.x, v.y, v.z)));
        },
    );
    assert_eq!(r, Ok(()));
    assert_eq!(*steps.borrow(), ["read", "fall", "set"]);
    // The speed we had (1, 2, 3) plus the push (1, 0, -2).
    assert_eq!(set_to.get(), Some((2.0, 2.0, 1.0)));
}

#[test]
fn a_real_call_with_no_push_reads_and_sets_no_speed() {
    let _roam = Roam::new("nopush", Some("free"));
    let (_vm, m) = script();
    let touched = Cell::new(false);
    let r = crate::ragdoll::call(
        &m,
        &plain_req(),
        |_| {
            touched.set(true);
            None
        },
        |_, _| true,
        |_, _| touched.set(true),
    );
    assert_eq!(r, Ok(()));
    assert!(!touched.get());
}

#[test]
fn a_real_call_with_a_push_it_cannot_add_to_is_refused_before_the_fall() {
    let _roam = Roam::new("nospeed", Some("free"));
    let (_vm, m) = script();
    let fell = Cell::new(false);
    let r = crate::ragdoll::call(
        &m,
        &push_req(),
        |_| None,
        |_, _| {
            fell.set(true);
            true
        },
        |_, _| {},
    );
    assert_eq!(r, Err("no native"));
    assert!(!fell.get(), "the fall started with no speed to push from");
}
