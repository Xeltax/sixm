//! Our own models in the game: a shape of ours in the place of a stock one,
//! swapped while the title loads it. Off until a player turns it on.

mod commands;
mod fit;
mod format;
mod hook;
mod swaps;
mod watch;

use commands::Command;
use format::{Fingerprint, MAX_BYTES, MAX_PARTS, Stock, Target};
use std::{
    io::Read,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::*},
    },
};
use swaps::Swaps;
use watch::Watch;

#[derive(serde::Deserialize)]
struct Row {
    lod: u8,
    part: u16,
    low: [f32; 3],
    high: [f32; 3],
    points: (u32, String),
    triangles: (u32, String),
}
fn fp((len, h): (u32, String)) -> Result<Fingerprint, String> {
    if len == 0
        || len as usize > MAX_BYTES
        || h.len() != 64
        || !h.bytes().all(|x| x.is_ascii_hexdigit())
    {
        return Err("invalid fingerprint".into());
    }
    let sha256 = std::array::from_fn(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap());
    Ok(Fingerprint { len, sha256 })
}
fn read(path: &Path, max: usize) -> Result<Vec<u8>, String> {
    let meta = path
        .symlink_metadata()
        .map_err(|_| "missing local model file")?;
    if !meta.is_file() || meta.len() > max as u64 {
        return Err("not a regular file or too large".into());
    }
    let mut b = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(max as u64 + 1).read_to_end(&mut b))
        .map_err(|_| "model read failed")?;
    if b.len() > max {
        return Err("model file too large".into());
    }
    Ok(b)
}
// Catalogue is local operator input only. Never install it from a model.
fn catalogue(dir: &Path) -> Result<(Vec<Stock>, Vec<Fingerprint>), String> {
    let path = dir.join("targets.json");
    if !path.try_exists().map_err(|_| "catalogue error")? {
        return Ok((vec![], vec![]));
    }
    let rows: Vec<Row> =
        serde_json::from_slice(&read(&path, 65536)?).map_err(|_| "invalid targets.json")?;
    if !(1..=MAX_PARTS).contains(&rows.len()) {
        return Err("invalid target count".into());
    }
    let mut keys = Vec::new();
    let mut stocks: Vec<Stock> = Vec::new();
    let mut total = 0usize;
    for r in rows {
        let target = Target {
            part: r.part,
            lod: r.lod,
            vertices: fp(r.points)?,
            indices: fp(r.triangles)?,
        };
        if r.lod > 3
            || stocks
                .iter()
                .any(|s| (s.target.lod, s.target.part) == (r.lod, r.part))
        {
            return Err("duplicate or invalid LOD".into());
        }
        for k in [target.vertices, target.indices] {
            total += k.len as usize;
            if total > MAX_BYTES || keys.contains(&k) {
                return Err("ambiguous or oversized stock set".into());
            }
            keys.push(k);
        }
        stocks.push(Stock {
            target,
            low: r.low,
            high: r.high,
        });
    }
    Ok((stocks, keys))
}
fn load(dir: &Path, mut add: impl FnMut(&format::Part, Stock) -> Result<(), String>) -> Result<(), String> {
    let (mut stock, _) = catalogue(dir)?;
    if stock.is_empty() {
        return Err("need local targets.json".into());
    }
    let mut room = MAX_BYTES;
    for (i, item) in std::fs::read_dir(dir)
        .map_err(|_| "models folder inaccessible")?
        .enumerate()
    {
        if i >= 256 {
            return Err("too many folder entries".into());
        }
        let path = item.map_err(|_| "directory read failed")?.path();
        if path.extension().and_then(|x| x.to_str()) != Some("s6mo") {
            continue;
        }
        let b = read(&path, room)?;
        room -= b.len();
        for p in format::decode(&b, &stock)? {
            let i = stock
                .iter()
                .position(|x| x.target == p.target)
                .ok_or("duplicate target")?;
            let s = stock.swap_remove(i);
            add(&p, s)?;
        }
    }
    if !stock.is_empty() {
        return Err("missing model or detail level".into());
    }
    Ok(())
}

/// What `models on` switched on: swaps from a capture, or fitted as the game loads.
trait Live: hook::Find {
    fn disable(&self);
    fn status(&self) -> String;
}
impl Live for Swaps {
    fn disable(&self) {
        Swaps::disable(self)
    }
    fn status(&self) -> String {
        Swaps::status(self)
    }
}
impl Live for swaps::Lazy {
    fn disable(&self) {
        swaps::Lazy::disable(self)
    }
    fn status(&self) -> String {
        swaps::Lazy::status(self)
    }
}

struct State {
    capture: Option<Arc<Watch>>,
    observing: bool,
    active: Option<Arc<dyn Live>>,
}
static STATE: Mutex<State> = Mutex::new(State {
    capture: None,
    observing: false,
    active: None,
});
static UNLOADING: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
fn allowed(m: &larp_mod_api::Mod) -> bool {
    !crate::modeswitch::busy() && crate::story::free(m)
}
fn off(s: &mut State) -> Result<(), String> {
    if let Some(a) = &s.active {
        a.disable();
        hook::set(None)?;
        s.active = None
    }
    if s.observing {
        hook::watch(None)?;
        s.observing = false
    }
    s.capture = None;
    BUSY.store(false, Release);
    Ok(())
}
pub(super) fn command(m: &larp_mod_api::Mod, line: &str) -> Result<String, String> {
    let cmd = commands::parse(line)?;
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if UNLOADING.load(Acquire) {
        return Err("unloading".into());
    }
    match cmd {
        Command::Status => {
            return Ok(format!(
                "models {} watch={} {:?} {}",
                if s.active.is_some() {
                    "enabled, not proven"
                } else {
                    "off"
                },
                s.observing,
                hook::counts(),
                s.active.as_ref().map(|x| x.status()).unwrap_or_default()
            ));
        }
        Command::Enable(false) => {
            off(&mut s)?;
            return Ok("off for future loads".into());
        }
        Command::Find(_) => return Err("no proven name mapping; use models watch".into()),
        _ => {}
    }
    if !allowed(m) {
        return Err("free roam only".into());
    }
    if s.active.is_some() || s.observing {
        return Err("finish watch or use models off first".into());
    }
    let dir = m.data_dir().join("models");
    std::fs::create_dir_all(&dir).map_err(|_| "cannot create models folder")?;
    let msg = match cmd {
        Command::Watch(t) => {
            let w = Arc::new(Watch::new(t.0.into(), catalogue(&dir)?.1));
            hook::watch(Some(w.clone()))?;
            s.capture = Some(w);
            s.observing = true;
            "watching; stock only"
        }
        Command::Enable(true) => {
            let a: Arc<dyn Live> = match &s.capture {
                Some(w) => {
                    let mut x = Swaps::default();
                    load(&dir, |p, st| {
                        x.add(p, st, w.get(st.target.vertices)?, w.get(st.target.indices)?)
                            .map_err(String::from)
                    })?;
                    Arc::new(x)
                }
                None => {
                    let mut x = swaps::Lazy::default();
                    load(&dir, |p, st| x.add(p, st).map_err(String::from))?;
                    Arc::new(x)
                }
            };
            if !allowed(m) {
                return Err("left free roam".into());
            }
            hook::set(Some(a.clone() as Arc<dyn hook::Find>))?;
            s.active = Some(a);
            "enabled for loads from now on; keeps materials and extra streams"
        }
        _ => return Err("unknown command".into()),
    };
    BUSY.store(true, Release);
    Ok(msg.into())
}
pub(super) fn tick(m: &larp_mod_api::Mod) {
    if !BUSY.load(Acquire) {
        return;
    }
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if !allowed(m) {
        if off(&mut s).is_err() {
            m.log("models: stop pending")
        }
    } else if s.observing && s.capture.as_ref().is_some_and(|w| w.expired()) {
        if hook::watch(None).is_err() {
            return;
        }
        s.observing = false;
        let path = m.data_dir().join("models").join(format!(
            "watch-{}.txt",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
        ));
        if let Some(w) = &s.capture {
            use std::io::Write;
            match std::fs::File::create_new(path).and_then(|f| {
                let mut out = std::io::BufWriter::new(f);
                w.save(&mut out)?;
                out.flush()
            }) {
                Ok(()) => m.log("models: watch saved in models folder"),
                Err(_) => m.log("models: cannot save watch"),
            }
        }
    }
}

pub(super) fn stop() {
    UNLOADING.store(true, Release);
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    // Calling stop directly consumes the page even on timeout. First detach
    // using the retryable API: the only failure for an active page is a drain
    // timeout. Never return to the unloader while this DLL is still in use.
    while off(&mut s).is_err() {
        std::thread::yield_now()
    }
    // With the callback disabled, WORK empty and all previous users drained,
    // a timeout here can only concern the permanent pass-through stub.
    let _stub_idle = hook::stop();
}

/// The maker for now (no maker tool yet): `OWN_MODELS_DIR=<folder with targets.json> cargo test -p sixm
/// --lib own_models::maker -- --ignored` writes `diamond.s6mo` there, a diamond filling each listed
/// part's box, in place of every listed stock part.
#[cfg(test)]
mod maker {
    use super::format::{Corner, Part, encode};

    fn diamond(low: [f32; 3], high: [f32; 3]) -> (Vec<Corner>, Vec<[u32; 3]>) {
        let c = [(low[0] + high[0]) / 2., (low[1] + high[1]) / 2.];
        let r = 0.95 * ((high[0] - low[0]).min(high[1] - low[1])) / 2.;
        let mid = (low[2] + high[2]) / 2.;
        let ring: Vec<[f32; 3]> = (0..4)
            .map(|i| {
                let a = i as f32 * std::f32::consts::FRAC_PI_2;
                [c[0] + r * a.cos(), c[1] + r * a.sin(), mid]
            })
            .collect();
        let (top, bottom) = ([c[0], c[1], high[2]], [c[0], c[1], low[2]]);
        let mut corners = Vec::new();
        let mut triangles = Vec::new();
        for i in 0..4 {
            let (a, b) = (ring[i], ring[(i + 1) % 4]);
            for (tip, up) in [(top, true), (bottom, false)] {
                let tri = if up { [a, b, tip] } else { [b, a, tip] };
                let u = [0, 1, 2].map(|k| tri[1][k] - tri[0][k]);
                let v = [0, 1, 2].map(|k| tri[2][k] - tri[0][k]);
                let n = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
                let len = n.iter().map(|x| x * x).sum::<f32>().sqrt();
                let normal = n.map(|x| x / len);
                let first = corners.len() as u32;
                for position in tri {
                    corners.push(Corner { position, normal, rgba: [230, 40, 160, 255] });
                }
                triangles.push([first, first + 1, first + 2]);
            }
        }
        (corners, triangles)
    }

    #[test]
    #[ignore]
    fn make_diamond() {
        let dir = std::path::PathBuf::from(std::env::var("OWN_MODELS_DIR").expect("OWN_MODELS_DIR"));
        let (stock, _) = super::catalogue(&dir).unwrap();
        assert!(!stock.is_empty(), "no targets.json");
        let parts: Vec<Part> = stock
            .iter()
            .map(|s| {
                let (corners, triangles) = diamond(s.low, s.high);
                Part { target: s.target, corners, triangles }
            })
            .collect();
        let bytes = encode(&parts, &stock).unwrap();
        assert_eq!(super::format::decode(&bytes, &stock).unwrap(), parts);
        std::fs::write(dir.join("diamond.s6mo"), bytes).unwrap();
    }

    #[test]
    fn diamond_stays_in_its_box() {
        let (c, t) = diamond([-0.418, -0.418, 0.], [0.418, 0.418, 2.234]);
        assert_eq!((c.len(), t.len()), (24, 8));
        assert!(c.iter().all(|c| c.position.iter().zip([-0.418, -0.418, 0.]).zip([0.418, 0.418, 2.234])
            .all(|((v, lo), hi)| (lo..=hi).contains(v))));
    }
}
