//! The title's script markers: `_CREATE_MARKER`, `_REMOVE_MARKER`.
//!
//! `_CREATE_MARKER` takes one pointer, to a typed script object, and returns
//! an int handle (0 when it refuses). The object's first word points at its
//! type's table, whose word at +10h is a 64-bit type id. The title reads the
//! fields after it with aligned 16-byte loads at +8h or +18h, so the object
//! sits 8 bytes past a 16-byte boundary. There are five kinds (the title's
//! own number for each is in brackets):
//!
//! | Kind | Type id | Fields |
//! |---|---|---|
//! | [0] model | `5BEAAD65474B79D6` | +8 model name (joaat, must be loaded), +18 position, +28 colour (joaat, `color_red` by default), +38 a vector, +48 scale, +58 alpha |
//! | [1] | `C712DB1799A73039` | +8, +18, +28 vectors, +38 float (1), +3C byte |
//! | [2] | `E13A804E0E7E7522` | +8 position, +18/+19/+1A bytes, +1C float, then eight optional floats (+20 + 8n, set when the byte at +24 + 8n is 1) |
//! | [3] | `6529C699C1471283` | +8, +18 vectors, +28 float (1) |
//! | [5] | `E29F10F0F1BA392D` | +8 byte, +18, +28 vectors, +38, +40 pairs of floats |
//!
//! Kind [2] takes the rest of its look (and its eight floats, unless set)
//! from the title's marker settings, and with +19 at 0 it also makes a
//! trigger around the position. `_REMOVE_MARKER` takes the handle.
//!
//! Found by reading the title's handlers (`docs/dev/races.md`); the names
//! of the three natives are from the public GTA VI hash database.

use larp_mod_api::{Args, Mod, Vector3, game};

pub const CREATE: u64 = 0x3EE3_A8ED_B00C_611A;
pub const REMOVE: u64 = 0xAD5D_E3C4_D6CD_6A2C;

/// Bytes of the largest object, from its type word on.
const SIZE: usize = 0x70;

/// A kind's title number, its type id, where its position goes, and its
/// fields' defaults (offset, value) as the title's own constructor sets
/// them.
pub struct Kind {
    pub number: u8,
    pub type_id: u64,
    pub position_at: usize,
}

pub const KINDS: [Kind; 5] = [
    Kind { number: 0, type_id: 0x5BEA_AD65_474B_79D6, position_at: 0x18 },
    Kind { number: 1, type_id: 0xC712_DB17_99A7_3039, position_at: 0x08 },
    Kind { number: 2, type_id: 0xE13A_804E_0E7E_7522, position_at: 0x08 },
    Kind { number: 3, type_id: 0x6529_C699_C147_1283, position_at: 0x08 },
    Kind { number: 5, type_id: 0xE29F_10F0_F1BA_392D, position_at: 0x18 },
];

pub fn kind(number: u8) -> Option<&'static Kind> {
    KINDS.iter().find(|k| k.number == number)
}

/// The title's name hash.
pub fn joaat(text: &str) -> u32 {
    let mut h: u32 = 0;
    for b in text.bytes() {
        h = h.wrapping_add(u32::from(b.to_ascii_lowercase()));
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

/// A marker object, built field by field. Offsets count from the object's
/// type word.
#[derive(Clone)]
pub struct Desc {
    pub kind: &'static Kind,
    bytes: [u8; SIZE],
}

impl Desc {
    /// A kind with the title's defaults and the position set.
    pub fn new(kind: &'static Kind, at: Vector3) -> Self {
        let mut d = Self { kind, bytes: [0; SIZE] };
        match kind.number {
            0 => {
                d.uint(0x28, joaat("color_red"));
                d.vec4(0x48, [1.0; 4]);
                d.float(0x58, 1.0);
            }
            1 => {
                d.float(0x38, 1.0);
            }
            3 => {
                d.float(0x28, 1.0);
            }
            5 => {
                d.float(0x38, 1.0);
                d.float(0x3C, 1.0);
                d.float(0x40, 1.0);
                d.float(0x44, 1.0);
            }
            _ => {}
        }
        d.vec4(kind.position_at, [at.x, at.y, at.z, 0.0]);
        d
    }
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    fn fits(&self, at: usize, len: usize) -> bool {
        at >= 8 && at + len <= SIZE
    }
    pub fn byte(&mut self, at: usize, v: u8) -> bool {
        self.fits(at, 1) && {
            self.bytes[at] = v;
            true
        }
    }
    pub fn uint(&mut self, at: usize, v: u32) -> bool {
        self.fits(at, 4) && {
            self.bytes[at..at + 4].copy_from_slice(&v.to_le_bytes());
            true
        }
    }
    pub fn float(&mut self, at: usize, v: f32) -> bool {
        self.uint(at, v.to_bits())
    }
    pub fn vec4(&mut self, at: usize, v: [f32; 4]) -> bool {
        self.fits(at, 16) && v.iter().enumerate().all(|(i, f)| self.float(at + 4 * i, *f))
    }
    /// Kind [2]'s optional float `n` (0..8), set.
    pub fn option(&mut self, n: usize, v: f32) -> bool {
        n < 8 && self.float(0x20 + 8 * n, v) && self.byte(0x24 + 8 * n, 1)
    }
}

#[repr(C, align(16))]
struct Aligned([u8; SIZE + 16]);

/// Makes the marker; its handle, or `None` when the title refused it.
pub fn create(m: &Mod, desc: &Desc) -> Option<i32> {
    let table: [u64; 3] = [0, 0, desc.kind.type_id];
    let mut buf = Aligned([0; SIZE + 16]);
    // The object starts 8 bytes past the 16-byte boundary.
    let object = &mut buf.0[8..8 + SIZE];
    object.copy_from_slice(&desc.bytes);
    object[..8].copy_from_slice(&(table.as_ptr() as u64).to_le_bytes());
    let at = object.as_mut_ptr();
    let handle = m.call(CREATE, &Args::new().ptr(at))?.int();
    (handle != 0).then_some(handle)
}

pub fn remove(m: &Mod, handle: i32) {
    let _ = m.call(REMOVE, &Args::new().int(handle));
}

pub fn supported(m: &Mod) -> bool {
    m.native_exists(CREATE) && m.native_exists(REMOVE)
}

/// A race checkpoint (kind [2]) as races use it: the game's look, no
/// trigger of its own (+19h: with one, the title takes the checkpoint away
/// when the player reaches it, and the race server decides that), the beam
/// when `beam` (+1Ah), the finish flag when `finish` (+18h).
pub fn checkpoint_desc(at: Vector3, beam: bool, finish: bool) -> Desc {
    let mut d = Desc::new(kind(2).expect("kind 2"), at);
    d.byte(0x18, u8::from(finish));
    d.byte(0x19, 1);
    d.byte(0x1A, u8::from(beam));
    d
}

pub fn checkpoint(m: &Mod, at: Vector3, beam: bool, finish: bool) -> Option<i32> {
    create(m, &checkpoint_desc(at, beam, finish))
}

/// Kind [0]'s models (the title's marker model list): the race chevron, a
/// cylinder with a ring on the ground, and a cylinder in the objective pink.
pub const MODEL_CHEVRON: u32 = 0x0C5B_4035;
pub const MODEL_CYLINDER: u32 = 0x94FD_AE17;
pub const MODEL_CYLINDER_PINK: u32 = 0xEC03_2ADD;

/// A model marker (kind [0]) of `model` (one of the list above) at `at`,
/// turned by `rotation` (degrees about x, y and z). The chevron unturned
/// lies flat pointing north; 90 about x stands it up pointing up; z turns
/// it like a heading.
pub fn model_desc(model: u32, at: Vector3, rotation: [f32; 3]) -> Desc {
    let mut d = Desc::new(kind(0).expect("kind 0"), at);
    d.uint(0x08, model);
    d.vec4(0x38, [rotation[0], rotation[1], rotation[2], 0.0]);
    d
}

pub fn model_marker(m: &Mod, model: u32, at: Vector3, rotation: [f32; 3]) -> Option<i32> {
    create(m, &model_desc(model, at, rotation))
}

/// Markers made from the console, for `marker clear`.
static LAB: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());

/// One field set from the console: `<hex offset><type>=<value>`, type
/// `b` byte, `i` u32, `f` float, `h` name hash, `v` vector (`x,y,z` or
/// `here`), `o` kind [2]'s optional float (offset is its number).
fn set(d: &mut Desc, token: &str, here: Vector3) -> Result<(), String> {
    let (key, value) = token.split_once('=').ok_or_else(|| format!("{token}: want <offset><type>=<value>"))?;
    let (off, ty) = key.split_at(key.len().saturating_sub(1));
    let off = usize::from_str_radix(off, 16).map_err(|_| format!("{token}: offset is hex"))?;
    let num = |v: &str| v.parse::<f32>().map_err(|_| format!("{token}: not a number"));
    let ok = match ty {
        "b" => d.byte(off, value.parse().map_err(|_| format!("{token}: not a byte"))?),
        "i" => d.uint(off, value.parse().map_err(|_| format!("{token}: not a number"))?),
        "f" => d.float(off, num(value)?),
        "h" => d.uint(off, joaat(value)),
        "o" => d.option(off, num(value)?),
        "v" => {
            let v = if value == "here" {
                [here.x, here.y, here.z, 0.0]
            } else if let Some(off) = value.strip_prefix("here+") {
                // `here+dx,dy,dz`: a place near the marker's own.
                let p: Vec<f32> = off.split(',').map(num).collect::<Result<_, _>>()?;
                let p = |i: usize| p.get(i).copied().unwrap_or(0.0);
                [here.x + p(0), here.y + p(1), here.z + p(2), 0.0]
            } else {
                let p: Vec<f32> = value.split(',').map(num).collect::<Result<_, _>>()?;
                let p = |i: usize| p.get(i).copied().unwrap_or(0.0);
                [p(0), p(1), p(2), p(3)]
            };
            d.vec4(off, v)
        }
        _ => return Err(format!("{token}: type is one of b i f h v o")),
    };
    ok.then_some(()).ok_or_else(|| format!("{token}: offset out of range"))
}

/// Where kind [0] looks its model up (1.0.2.1): a sorted array of 16-byte
/// entries (name hash, then a pointer to the model's settings) and its count.
const MODELS_AT: usize = 0x999_F450;
const MODELS_COUNT_AT: usize = 0x999_F458;

fn peek<T: Copy + Default>(at: usize) -> T {
    let mut out = T::default();
    if crate::pool::readable(at, std::mem::size_of::<T>()) {
        // SAFETY: the bytes were just found readable; T is plain data.
        out = unsafe { (at as *const T).read_unaligned() };
    }
    out
}

/// `marker models`: the names kind [0] takes, as hashes, with the first
/// words of each one's settings (also written to the log).
fn models(m: &Mod) -> Result<String, String> {
    let base = crate::pool::title().ok_or("no title")?;
    let (list, count): (usize, u16) = (peek(base + MODELS_AT), peek(base + MODELS_COUNT_AT));
    let mut lines = vec![format!("{count} marker models at {list:#x}")];
    for i in 0..usize::from(count).min(64) {
        let e = list + 16 * i;
        let (hash, at): (u32, usize) = (peek(e), peek(e + 8));
        let words: Vec<String> = (0..0x30).step_by(4).map(|o| format!("{:08X}", peek::<u32>(at + o))).collect();
        lines.push(format!("{hash:08X} @{at:#x}: {}", words.join(" ")));
    }
    for l in &lines {
        m.log(&format!("marker models: {l}"));
    }
    Ok(lines.join("\n"))
}

/// The console's `marker` command: `marker <kind> [fields]`, `marker clear`.
pub fn command<'a>(m: &Mod, mut w: impl Iterator<Item = &'a str>) -> Result<String, String> {
    if !supported(m) {
        return Err("this build has no script markers".into());
    }
    let first = w.next().ok_or("marker <0|1|2|3|5> [<offset><b|i|f|h|v|o>=<value> ...] | marker clear | marker models")?;
    if first == "clear" {
        let all = std::mem::take(&mut *LAB.lock().unwrap_or_else(|e| e.into_inner()));
        for h in &all {
            remove(m, *h);
        }
        return Ok(format!("removed {} markers", all.len()));
    }
    if first == "models" {
        return models(m);
    }
    let kind = first.parse().ok().and_then(kind).ok_or("kind is 0, 1, 2, 3 or 5")?;
    let player = game::player_ped(m).ok_or("no player")?;
    let (here, _) = crate::world::ahead_of(m, player, 8.0).ok_or("no player position")?;
    let mut d = Desc::new(kind, here);
    for token in w {
        set(&mut d, token, here)?;
    }
    match create(m, &d) {
        Some(h) => {
            LAB.lock().unwrap_or_else(|e| e.into_inner()).push(h);
            Ok(format!("marker [{}] made: handle {h}", kind.number))
        }
        None => Err(format!("the title refused marker [{}]", kind.number)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_hash_the_titles_way() {
        assert_eq!(joaat("color_red"), 0x333F_C632);
        assert_eq!(joaat("color_objective"), 0x0490_DEB3);
    }

    #[test]
    fn a_kind_starts_from_the_titles_defaults_with_its_position() {
        let d = Desc::new(kind(0).unwrap(), Vector3::new(1.0, 2.0, 3.0));
        let f = |at: usize| f32::from_le_bytes(d.bytes[at..at + 4].try_into().unwrap());
        assert_eq!((f(0x18), f(0x1C), f(0x20)), (1.0, 2.0, 3.0));
        assert_eq!(u32::from_le_bytes(d.bytes[0x28..0x2C].try_into().unwrap()), 0x333F_C632);
        assert_eq!((f(0x48), f(0x58)), (1.0, 1.0));
        let d = Desc::new(kind(2).unwrap(), Vector3::new(1.0, 2.0, 3.0));
        assert_eq!(&d.bytes[8..20], [1.0f32, 2.0, 3.0].map(f32::to_le_bytes).concat().as_slice());
    }

    #[test]
    fn a_race_checkpoint_has_no_trigger_and_says_beam_and_finish() {
        let d = checkpoint_desc(Vector3::new(1.0, 2.0, 3.0), true, false);
        assert_eq!(&d.bytes[0x18..0x1B], [0, 1, 1]);
        let d = checkpoint_desc(Vector3::new(1.0, 2.0, 3.0), false, true);
        assert_eq!(&d.bytes[0x18..0x1B], [1, 1, 0]);
        assert!(d.bytes[0x20..].iter().all(|b| *b == 0), "the game's own settings");
    }

    #[test]
    fn a_model_marker_names_its_model_and_turn() {
        let d = model_desc(MODEL_CHEVRON, Vector3::new(1.0, 2.0, 3.0), [90.0, -20.0, 45.0]);
        assert_eq!(u32::from_le_bytes(d.bytes[8..12].try_into().unwrap()), MODEL_CHEVRON);
        assert_eq!(&d.bytes[0x18..0x24], [1.0f32, 2.0, 3.0].map(f32::to_le_bytes).concat().as_slice());
        assert_eq!(&d.bytes[0x38..0x44], [90.0f32, -20.0, 45.0].map(f32::to_le_bytes).concat().as_slice());
    }

    #[test]
    fn console_fields_land_where_they_say() {
        let here = Vector3::new(5.0, 6.0, 7.0);
        let mut d = Desc::new(kind(2).unwrap(), here);
        set(&mut d, "18b=1", here).unwrap();
        set(&mut d, "1cf=2.5", here).unwrap();
        set(&mut d, "2o=40", here).unwrap();
        set(&mut d, "40v=here+1,-2,0.5", here).unwrap();
        assert_eq!(&d.bytes[0x40..0x4C], [6.0f32, 4.0, 7.5].map(f32::to_le_bytes).concat().as_slice());
        assert_eq!(d.bytes[0x18], 1);
        assert_eq!(&d.bytes[0x1C..0x20], 2.5f32.to_le_bytes());
        assert_eq!((&d.bytes[0x30..0x34], d.bytes[0x34]), (&40f32.to_le_bytes()[..], 1));
        assert!(set(&mut d, "70b=1", here).is_err());
        assert!(set(&mut d, "0i=1", here).is_err(), "the type word is ours");
        assert!(set(&mut d, "8x=1", here).is_err());
    }
}
