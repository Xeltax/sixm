//! Props the server's scripts hang on players (`props.attach` there), as this
//! game was told in event [`EVENT`]. [`crate::held`] makes each one and hangs
//! it on that player's copy, or on our own player.
//!
//! Forgotten when the connection ends: the server sends them all again when
//! the player is back in.
use std::collections::BTreeMap;
use std::sync::Mutex;

use serde_json::Value as Json;

/// The server's event; resources never hear it from a server that offered
/// props (see [`ours`]).
pub const EVENT: &str = "sixm:attach";
/// Most kept: the server keeps fewer; this only bounds a wrong server.
const MOST: usize = 4096;

/// One prop: on player `holder`, the bone with the game's tag `tag`, offset in
/// metres and turned in degrees in that bone's frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hung {
    pub holder: u32,
    pub model: u64,
    pub tag: u16,
    pub offset: [f32; 3],
    pub rotation: [f32; 3],
}

static KNOWN: Mutex<BTreeMap<u64, Hung>> = Mutex::new(BTreeMap::new());

fn known() -> std::sync::MutexGuard<'static, BTreeMap<u64, Hung>> {
    KNOWN.lock().unwrap_or_else(|e| e.into_inner())
}

fn three(v: &Json) -> Option<[f32; 3]> {
    let a = v.as_array().filter(|a| a.len() == 3)?;
    let f = |i: usize| a[i].as_f64().map(|x| x as f32).filter(|x| x.is_finite());
    Some([f(0)?, f(1)?, f(2)?])
}

/// What one [`EVENT`] says: a prop on (`Some`) or off (`None`).
fn read(args: &[Json]) -> Option<(u64, Option<Hung>)> {
    let id = args.get(1)?.as_u64()?;
    match (args.first()?.as_str()?, args.len()) {
        ("gone", 2) => Some((id, None)),
        ("set", 7) => {
            let holder = u32::try_from(args[2].as_u64()?).ok()?;
            let model = u64::from_str_radix(args[3].as_str()?, 16)
                .ok()
                .filter(|m| *m != 0)?;
            let tag = u16::try_from(args[4].as_u64()?).ok()?;
            Some((
                id,
                Some(Hung {
                    holder,
                    model,
                    tag,
                    offset: three(&args[5])?,
                    rotation: three(&args[6])?,
                }),
            ))
        }
        _ => None,
    }
}

/// Whether event `name` is the server's [`EVENT`] for this game: only on a
/// connection that negotiated [`ATTACHED_PROPS`] (`mod_bits`, `None` when
/// not connected). Elsewhere, as with an older server, the name is an
/// ordinary event for resources.
///
/// [`ATTACHED_PROPS`]: larp_net::world::ATTACHED_PROPS
pub fn ours(name: &str, mod_bits: Option<u32>) -> bool {
    name == EVENT && mod_bits.is_some_and(|b| b & larp_net::world::ATTACHED_PROPS != 0)
}

/// Takes one [`EVENT`] from the server.
pub fn apply(args: &[Json]) {
    let Some((id, hung)) = read(args) else { return };
    let mut k = known();
    match hung {
        Some(h) if k.len() < MOST || k.contains_key(&id) => {
            k.insert(id, h);
        }
        Some(_) => {}
        None => {
            k.remove(&id);
        }
    }
}

/// Every prop now on, by the server's number.
pub fn all() -> Vec<(u64, Hung)> {
    known().iter().map(|(id, h)| (*id, *h)).collect()
}

pub fn any() -> bool {
    !known().is_empty()
}

/// The connection ended: nothing known holds any more.
pub fn clear() {
    known().clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_session_with_props_takes_the_event() {
        use larp_net::world::ATTACHED_PROPS;
        assert!(ours(EVENT, Some(ATTACHED_PROPS | 1)));
        // An older server: the name is any resource's event.
        assert!(!ours(EVENT, Some(!ATTACHED_PROPS)));
        assert!(!ours(EVENT, Some(0)));
        assert!(!ours(EVENT, None));
        assert!(!ours("sixm:other", Some(ATTACHED_PROPS)));
        // A server from before props, with every other feature (large model packs
        // too, the bit this one first sat on): a resource's `sixm:attach` stays its own.
        use larp_net::world::LARGE_MODEL_PACKS;
        assert!(!ours(EVENT, Some(LARGE_MODEL_PACKS | 1)));
    }

    #[test]
    fn reads_what_the_server_sends() {
        let set = [
            json!("set"),
            json!(3),
            json!(7),
            json!("e50a171b5f9e0e4b"),
            json!(22798),
            json!([0.1, 0, -0.05]),
            json!([0, 90, 180]),
        ];
        assert_eq!(
            read(&set),
            Some((
                3,
                Some(Hung {
                    holder: 7,
                    model: 0xe50a171b5f9e0e4b,
                    tag: 22798,
                    offset: [0.1, 0., -0.05],
                    rotation: [0., 90., 180.],
                })
            ))
        );
        assert_eq!(read(&[json!("gone"), json!(3)]), Some((3, None)));
        let mut bad = set.clone();
        bad[4] = json!(70000);
        assert_eq!(read(&bad), None);
        bad = set.clone();
        bad[3] = json!("0");
        assert_eq!(read(&bad), None);
        bad = set.clone();
        bad[5] = json!([0, 0]);
        assert_eq!(read(&bad), None);
        assert_eq!(read(&set[..6]), None);
        assert_eq!(read(&[json!("other"), json!(1)]), None);
    }
}
