//! Where the pictures go: the streaming targets ("outputs"). Every target speaks the projector's
//! protocol and is driven by ezdisplay.rs:
//!   - the projector from the configuration;
//!   - devices added in the panel by address (another Acer or EZCast projector, an EZCast dongle,
//!     a PC with acermiracast-client that does not check in);
//!   - PCs running acermiracast-client, which check in every 10 s (POST /api/client) from their
//!     address. A client nobody has allowed yet waits in the panel and gets no picture; allowed
//!     and turned-away ids are saved. A client that stops checking in is dropped after
//!     CLIENT_TIMEOUT.
//! Every source (hub.rs) has a place on each target it is on, like a presenter in the projector's
//! conference control: full screen, left or right half, one of four quarters, or background
//! (shown full screen only while nothing else is there). A source that starts sending video goes
//! to its targets (a list of output ids, or None for the outputs marked "default": Win+K, senders
//! without targets) and gets a place there like a new presenter: alone in full, two side by side,
//! then quarters (auto_place). The panel moves it anywhere (set_place); whoever was in the way is
//! taken off. When one leaves, one left alone fills the screen and two go side by side (reflow).
//! One source in full is passed through unchanged, anything else is put together here
//! (compose.rs). With nothing on it a target shows its standby picture, or nothing (a client then
//! closes its window). The projector's own split cannot be used: it tells presenters apart by
//! their IP address, and every stream from here comes from the same address.
//! Devices, the clients' approval and the "default" switches are saved in `store` (JSON) when
//! there is one (systemd StateDirectory).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::compose::Compositor;
use crate::ezdisplay::{Output, Settings};
use crate::hub::{Hub, SessionInfo, log};

const CLIENT_TIMEOUT: Duration = Duration::from_secs(35);
/// clients and devices together; as many clients again may wait for approval
const MAX_CLIENTS: usize = 16;
/// split screen for an acermiracast-client: the rack PC's ffplay fell behind at 30 per second
/// (40 skips a minute) and keeps up with 15
const CLIENT_FPS: u32 = 15;

/// Where a source is on a target.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    Full,
    Left,
    Right,
    /// quarters: top left, top right, bottom left, bottom right
    Q1,
    Q2,
    Q3,
    Q4,
    /// full screen while nothing else is on the target
    Background,
}

impl Place {
    const ALL: [Place; 8] = [Place::Full, Place::Left, Place::Right, Place::Q1, Place::Q2, Place::Q3, Place::Q4, Place::Background];
    const QUARTERS: [Place; 4] = [Place::Q1, Place::Q2, Place::Q3, Place::Q4];

    pub fn name(self) -> &'static str {
        ["full", "left", "right", "q1", "q2", "q3", "q4", "background"][Place::ALL.iter().position(|p| *p == self).unwrap()]
    }

    pub fn parse(name: &str) -> Option<Place> {
        Place::ALL.into_iter().find(|p| p.name() == name)
    }

    /// (x, y, width, height) in a picture of `w` x `h`, even numbers for the chroma planes; the
    /// halves keep the picture's shape and sit in the middle, like on the projector.
    pub fn rect(self, w: usize, h: usize) -> (usize, usize, usize, usize) {
        let (tw, th) = (w / 2 & !1, h / 2 & !1);
        let mid = (h - th) / 2 & !1;
        match self {
            Place::Full | Place::Background => (0, 0, w, h),
            Place::Left => (0, mid, tw, th),
            Place::Right => (tw, mid, tw, th),
            Place::Q1 => (0, 0, tw, th),
            Place::Q2 => (tw, 0, tw, th),
            Place::Q3 => (0, th, tw, th),
            Place::Q4 => (tw, th, tw, th),
        }
    }

    fn overlaps(self, other: Place) -> bool {
        let ((ax, ay, aw, ah), (bx, by, bw, bh)) = (self.rect(1280, 720), other.rect(1280, 720));
        ax < bx + bw && bx < ax + aw && ay < by + bh && by < ay + ah
    }
}

fn in_front(places: &[(u64, Place)]) -> Vec<Place> {
    places.iter().map(|(_, p)| *p).filter(|p| *p != Place::Background).collect()
}

/// Where a new source goes, like a new presenter on the projector: alone in full, two side by
/// side, then quarters; the others move to make room. None when the screen is full.
fn auto_place(places: &mut [(u64, Place)]) -> Option<Place> {
    if in_front(places).is_empty() {
        return Some(Place::Full);
    }
    let mut trial = places.to_vec();
    for (_, p) in trial.iter_mut().filter(|(_, p)| *p == Place::Full) {
        *p = Place::Left;
    }
    let used = in_front(&trial);
    let mut free = None;
    if !used.iter().any(|p| Place::QUARTERS.contains(p)) {
        free = [Place::Left, Place::Right].into_iter().find(|h| !used.contains(h));
    }
    if free.is_none() {
        for (_, p) in trial.iter_mut() {
            *p = match *p { Place::Left => Place::Q1, Place::Right => Place::Q2, other => other };
        }
        let used = in_front(&trial);
        free = Place::QUARTERS.into_iter().find(|q| !used.contains(q));
    }
    if free.is_some() {
        places.copy_from_slice(&trial);
    }
    free
}

/// After a source left: one left alone fills the screen, two go side by side.
fn reflow(places: &mut [(u64, Place)]) {
    let mut front: Vec<&mut Place> = places.iter_mut().map(|(_, p)| p).filter(|p| **p != Place::Background).collect();
    match front.len() {
        1 => *front[0] = Place::Full,
        2 => {
            front.sort_by_key(|p| Place::ALL.iter().position(|q| q == &**p));
            *front[0] = Place::Left;
            *front[1] = Place::Right;
        }
        _ => {}
    }
}

/// What a client asks for when it checks in.
#[derive(Clone, PartialEq)]
pub struct CheckIn {
    pub id: String,
    pub name: String,
    /// standby picture while nothing is shown
    pub standby: bool,
    /// gets Win+K and senders without targets
    pub default: bool,
}

struct Target {
    /// "projector", the id the client sent or the id made from a device's name
    id: String,
    name: String,
    /// gets presentations without targets; switched in the panel
    default: bool,
    standby: bool,
    /// the client's address and what it asked for; None for the projector and devices (never dropped)
    client: Option<(IpAddr, CheckIn, Instant)>,
    /// a device's address, added in the panel
    device: Option<String>,
    out: Output,
    /// the sources on it and where
    places: Vec<(u64, Place)>,
    /// sources already put here (or taken off in the panel): not placed again
    seen: HashSet<u64>,
    /// what it shows now
    show: Vec<(u64, Place)>,
    /// the sources decoded for the split screen (every source on it, also those not on screen)
    fed: Vec<u64>,
    mix: Option<Compositor>,
}

impl Target {
    fn wants(&self, s: &SessionInfo) -> bool {
        s.targets.as_ref().map_or(self.default, |list| list.contains(&self.id))
    }

    fn kind(&self) -> &'static str {
        if self.client.is_some() { "client" } else if self.device.is_some() { "device" } else { "projector" }
    }

    fn address(&self) -> Option<String> {
        self.client.as_ref().map(|(ip, _, _)| ip.to_string()).or_else(|| self.device.clone())
    }
}

struct State {
    targets: Vec<Target>,
    /// client id -> allowed (true) or turned away (false) in the panel; saved
    clients: HashMap<String, bool>,
    /// clients checking in that are not allowed (yet)
    waiting: HashMap<String, (IpAddr, CheckIn, Instant)>,
    /// default on/off chosen in the panel, kept while a client is away; saved
    chosen: HashMap<String, bool>,
}

/// Every clone works on the same outputs.
#[derive(Clone)]
pub struct Outputs {
    hub: Arc<Hub>,
    /// settings for new clients and devices: picture size, room name, standby picture
    template: Settings,
    fps: u32,
    store: Option<PathBuf>,
    state: Arc<Mutex<State>>,
}

fn prune(st: &mut State) {
    st.targets.retain(|t| {
        let keep = t.client.as_ref().is_none_or(|(_, _, seen)| seen.elapsed() < CLIENT_TIMEOUT);
        if !keep {
            log(format!("client '{}' stopped checking in, dropped", t.id));
        }
        keep
    });
    st.waiting.retain(|_, (_, _, seen)| seen.elapsed() < CLIENT_TIMEOUT);
}

fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id != "projector" && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// "TV Wohnzimmer" -> "tv-wohnzimmer", as acermiracast-client makes its id
fn id_from(name: &str) -> String {
    let id: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let id: String = id.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-").chars().take(28).collect();
    let id = id.trim_end_matches('-');
    if id.is_empty() || id == "projector" { "geraet".into() } else { id.into() }
}

/// An IPv4 address or a host name, like the projector's address in the configuration.
fn valid_host(host: &str) -> bool {
    (1..=253).contains(&host.len()) && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

impl Outputs {
    /// `projector`: its name, handle and whether it has a standby picture. `store`: the file
    /// with what was set up in the panel.
    pub fn new(hub: Arc<Hub>, template: Settings, fps: u32, projector: Option<(String, Output, bool)>, store: Option<PathBuf>) -> Outputs {
        let saved: Value = store.as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null);
        let switches = |key: &str| -> HashMap<String, bool> {
            saved[key].as_object().map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_bool()?))).collect()).unwrap_or_default()
        };
        let chosen = switches("default");
        let targets = projector
            .into_iter()
            .map(|(name, out, standby)| Target {
                id: "projector".into(), name, default: chosen.get("projector").copied().unwrap_or(true), standby,
                client: None, device: None, out, places: Vec::new(), seen: HashSet::new(), show: Vec::new(), fed: Vec::new(), mix: None,
            })
            .collect();
        let state = State { targets, clients: switches("clients"), waiting: HashMap::new(), chosen };
        let o = Outputs { hub, template, fps, store, state: Arc::new(Mutex::new(state)) };
        {
            let mut st = o.state.lock().unwrap();
            for d in saved["devices"].as_array().into_iter().flatten() {
                let (Some(id), Some(name), Some(host)) = (d["id"].as_str(), d["name"].as_str(), d["host"].as_str()) else { continue };
                if valid_id(id) && valid_host(host) && !st.targets.iter().any(|t| t.id == id) {
                    let t = o.device_target(id, name, host, d["default"] == true, d["standby"] != false);
                    st.targets.push(t);
                }
            }
        }
        o
    }

    fn output(&self, host: &str, label: String, standby: bool) -> Output {
        let settings = Settings {
            host: host.to_string(),
            stream_host: host.to_string(),
            select_input: false,
            label,
            standby: if standby { self.template.standby.clone() } else { Arc::new(Mutex::new(None)) },
            ..self.template.clone()
        };
        Output::start(settings, self.hub.clone())
    }

    fn device_target(&self, id: &str, name: &str, host: &str, default: bool, standby: bool) -> Target {
        Target {
            id: id.into(), name: name.into(), default, standby, client: None, device: Some(host.into()),
            out: self.output(host, format!("device {id}"), standby),
            places: Vec::new(), seen: HashSet::new(), show: Vec::new(), fed: Vec::new(), mix: None,
        }
    }

    fn client_target(&self, st: &State, ip: IpAddr, c: CheckIn) -> Target {
        let default = st.chosen.get(&c.id).copied().unwrap_or(c.default);
        log(format!("client '{}' ({}) at {ip} is an output", c.id, c.name));
        Target {
            id: c.id.clone(), name: c.name.clone(), default, standby: c.standby, device: None,
            out: self.output(&ip.to_string(), format!("client {}", c.id), c.standby),
            client: Some((ip, c, Instant::now())), places: Vec::new(), seen: HashSet::new(), show: Vec::new(), fed: Vec::new(), mix: None,
        }
    }

    fn save(&self, st: &State) {
        let Some(path) = &self.store else { return };
        let devices: Vec<Value> = st.targets.iter()
            .filter_map(|t| t.device.as_ref().map(|host| json!({"id": t.id, "name": t.name, "host": host, "default": t.default, "standby": t.standby})))
            .collect();
        let text = json!({"devices": devices, "clients": st.clients, "default": st.chosen}).to_string();
        let tmp = path.with_extension("tmp");
        if let Err(e) = fs::write(&tmp, text).and_then(|_| fs::rename(&tmp, path)) {
            log(format!("cannot save the outputs in {}: {e}", path.display()));
        }
    }

    pub fn send_video(&self, id: u64, unit: Vec<u8>, key: bool) {
        for t in self.state.lock().unwrap().targets.iter() {
            match &t.mix {
                Some(mix) if t.fed.contains(&id) => mix.feed(id, &unit),
                None if t.show.first().is_some_and(|(i, _)| *i == id) => t.out.send_video(unit.clone(), key),
                _ => {}
            }
        }
    }

    /// The session's sender is there but sends nothing new (a still shared screen).
    pub fn alive(&self, id: u64) {
        for t in self.state.lock().unwrap().targets.iter().filter(|t| t.mix.is_none() && t.show.first().is_some_and(|(i, _)| *i == id)) {
            t.out.alive();
        }
    }

    /// Works out again what every output shows; call after sessions or targets changed.
    pub fn refresh(&self) {
        let mut st = self.state.lock().unwrap();
        prune(&mut st);
        self.plan(&mut st);
    }

    fn plan(&self, st: &mut State) {
        let sessions = self.hub.sessions();
        let (w, h) = (self.template.width as usize, self.template.height as usize);
        for t in st.targets.iter_mut() {
            let before = t.places.len();
            t.places.retain(|(id, _)| sessions.iter().any(|s| s.id == *id));
            t.seen.retain(|id| sessions.iter().any(|s| s.id == *id));
            if t.places.len() < before {
                reflow(&mut t.places);
            }
            // a source counts once it sends video: a connection that only looks in changes nothing
            for s in sessions.iter().filter(|s| s.playing) {
                if t.seen.insert(s.id) && t.wants(s) {
                    let place = if s.background { Some(Place::Background) } else { auto_place(&mut t.places) };
                    t.places.extend(place.map(|p| (s.id, p)));
                }
            }
            let mut show: Vec<(u64, Place)> = t.places.iter().copied().filter(|(_, p)| *p != Place::Background).collect();
            if show.is_empty() {
                show.extend(t.places.iter().rev().find(|(_, p)| *p == Place::Background).map(|(id, _)| (*id, Place::Full)));
            }
            // one source alone in full screen goes through unchanged. With more than one source on the
            // target the VM composes, also full screen: every source keeps its decoder however it is
            // moved, and the picture goes on without waiting for a key frame from anybody.
            let ids: Vec<u64> = t.places.iter().map(|(id, _)| *id).collect();
            let compose = !show.is_empty() && (ids.len() > 1 || show[0].1 != Place::Full);
            let mut fed = if compose { ids } else { Vec::new() };
            if show == t.show && fed == t.fed && compose == t.mix.is_some() {
                continue;
            }
            let mut continued = false;
            if compose {
                let tiles: Vec<(u64, (usize, usize, usize, usize))> = show.iter().map(|(id, p)| (*id, p.rect(w, h))).collect();
                let result = match t.mix.as_mut() {
                    Some(mix) => mix.set_layout(&fed, &tiles).map(|()| continued = true),
                    None => {
                        let fps = if t.client.is_some() { self.fps.min(CLIENT_FPS) } else { self.fps };
                        Compositor::start(&fed, &tiles, t.out.clone(), w as u32, h as u32, fps).map(|mix| t.mix = Some(mix))
                    }
                };
                if let Err(e) = result {
                    log(format!("{}: no split screen ({e}), showing only the first source", t.name));
                    (t.mix, continued) = (None, false);
                    show = vec![(show[0].0, Place::Full)];
                    fed.clear();
                }
            } else {
                t.mix = None;
            }
            t.fed = fed;
            let names: Vec<String> = show.iter()
                .filter_map(|(id, p)| sessions.iter().find(|s| s.id == *id).map(|s| format!("{} ({})", s.source, p.name())))
                .collect();
            log(format!("{}: shows {}", t.name, if names.is_empty() { "nothing".to_string() } else { names.join(", ") }));
            if show.is_empty() {
                t.out.session_ended();
            } else {
                if !continued {
                    t.out.restart();
                }
                self.hub.request_idr();
            }
            t.show = show;
        }
    }

    /// A client checked in from `ip`: Ok(None) while it waits for approval in the panel, else
    /// Ok(Some(whether it gets presentations without targets)).
    pub fn client_seen(&self, ip: IpAddr, c: CheckIn) -> Result<Option<bool>, String> {
        if !valid_id(&c.id) {
            return Err("Ungültige ID (a-z, 0-9, -, höchstens 32 Zeichen, nicht \"projector\")".into());
        }
        let mut st = self.state.lock().unwrap();
        prune(&mut st);
        let taken = st.targets.iter().find(|t| t.id == c.id).map(|t| t.client.as_ref().map(|(addr, _, _)| *addr))
            .or_else(|| st.waiting.get(&c.id).map(|(addr, _, _)| Some(*addr)));
        match taken {
            Some(None) => return Err(format!("Die ID {} hat schon ein Gerät im Panel", c.id)),
            Some(Some(addr)) if addr != ip => return Err(format!("Die ID {} hat schon der Client an {addr}", c.id)),
            _ => {}
        }
        match st.clients.get(&c.id) {
            Some(true) => {}
            allowed => {
                let blocked = allowed == Some(&false);
                if !st.waiting.contains_key(&c.id) {
                    if st.waiting.len() >= MAX_CLIENTS {
                        return Err(format!("Schon {MAX_CLIENTS} Clients warten auf Freigabe"));
                    }
                    log(format!("client '{}' ({}) at {ip} {}", c.id, c.name, if blocked { "turned away" } else { "waits for approval in the panel" }));
                }
                st.waiting.insert(c.id.clone(), (ip, c, Instant::now()));
                return if blocked { Err("Im Panel abgelehnt".into()) } else { Ok(None) };
            }
        }
        if let Some(i) = st.targets.iter().position(|t| t.id == c.id) {
            let t = &mut st.targets[i];
            let (_, asked, seen) = t.client.as_mut().expect("checked above");
            if *asked == c {
                *seen = Instant::now();
                return Ok(Some(t.default));
            }
            // same client, started with other settings: set it up again
            st.targets.remove(i);
        }
        if st.targets.iter().filter(|t| t.kind() != "projector").count() >= MAX_CLIENTS {
            return Err(format!("Schon {MAX_CLIENTS} Clients und Geräte"));
        }
        let t = self.client_target(&st, ip, c);
        let default = t.default;
        st.targets.push(t);
        self.plan(&mut st);
        Ok(Some(default))
    }

    /// Panel: allow a client (it becomes an output at once) or turn it away.
    pub fn allow_client(&self, id: &str, allow: bool) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        prune(&mut st);
        if !st.waiting.contains_key(id) && !st.targets.iter().any(|t| t.id == id && t.client.is_some()) {
            return Err("Dieser Client meldet sich nicht mehr".into());
        }
        st.clients.insert(id.to_string(), allow);
        log(format!("panel: client '{id}' {}", if allow { "allowed" } else { "turned away" }));
        if allow {
            if let Some((ip, c, _)) = st.waiting.remove(id) {
                let t = self.client_target(&st, ip, c);
                st.targets.push(t);
            }
        } else if let Some(i) = st.targets.iter().position(|t| t.id == id) {
            let t = st.targets.remove(i);
            if let Some((ip, c, seen)) = t.client {
                st.waiting.insert(id.to_string(), (ip, c, seen));
            }
        }
        self.save(&st);
        self.plan(&mut st);
        Ok(())
    }

    /// Panel: a device that speaks the projector's protocol, at `host`. Ok(its id).
    pub fn add_device(&self, name: &str, host: &str, default: bool, standby: bool) -> Result<String, String> {
        let name: String = name.chars().filter(|c| !c.is_control()).take(40).collect::<String>().trim().to_string();
        let host = host.trim();
        if name.is_empty() {
            return Err("Bitte einen Namen angeben".into());
        }
        if !valid_host(host) {
            return Err("Bitte die IP-Adresse (oder den Namen im Netz) des Geräts angeben".into());
        }
        let mut st = self.state.lock().unwrap();
        prune(&mut st);
        if let Some(t) = st.targets.iter().find(|t| t.address().as_deref() == Some(host)) {
            return Err(format!("{host} ist schon da: {}", t.name));
        }
        if st.targets.iter().filter(|t| t.kind() != "projector").count() >= MAX_CLIENTS {
            return Err(format!("Schon {MAX_CLIENTS} Clients und Geräte"));
        }
        let base = id_from(&name);
        let free = |id: &str| !st.targets.iter().any(|t| t.id == id) && !st.waiting.contains_key(id) && !st.clients.contains_key(id);
        let id = (1..).map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") }).find(|id| free(id)).expect("endless");
        log(format!("panel: device '{id}' ({name}) at {host} added"));
        let t = self.device_target(&id, &name, host, default, standby);
        st.targets.push(t);
        self.save(&st);
        self.plan(&mut st);
        Ok(id)
    }

    /// Panel: remove a device, or forget a client (if it keeps checking in, it waits again).
    pub fn remove(&self, id: &str) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        let i = st.targets.iter().position(|t| t.id == id).ok_or("Dieses Gerät ist nicht mehr da")?;
        if st.targets[i].kind() == "projector" {
            return Err("Der Beamer kommt aus der Konfiguration (acermiracast.json)".into());
        }
        let t = st.targets.remove(i);
        log(format!("panel: {} '{id}' removed", t.kind()));
        st.clients.remove(id);
        st.chosen.remove(id);
        self.save(&st);
        self.plan(&mut st);
        Ok(())
    }

    /// Panel: put a source on a target at `place`, or take it off (None). One in full screen moves
    /// to the other half or a quarter, halves become quarters; whoever is still in the way is taken
    /// off that target. Full screen takes everybody else off.
    pub fn set_place(&self, session: u64, target: &str, place: Option<Place>) -> Result<(), String> {
        let s = self.hub.session(session).ok_or("Diese Übertragung läuft nicht mehr")?;
        let mut st = self.state.lock().unwrap();
        let t = st.targets.iter_mut().find(|t| t.id == target).ok_or("Dieses Ziel ist nicht mehr da")?;
        t.seen.insert(session);
        let had = t.places.iter().any(|(id, _)| *id == session);
        t.places.retain(|(id, _)| *id != session);
        match place {
            None if had => reflow(&mut t.places),
            None => {}
            Some(Place::Background) => t.places.push((session, Place::Background)),
            Some(p) => {
                // make room like the projector: full screen moves to the other half, halves to quarters
                for (_, q) in t.places.iter_mut() {
                    *q = match (*q, p) {
                        (Place::Full, Place::Left) => Place::Right,
                        (Place::Full, Place::Right) => Place::Left,
                        (Place::Full, Place::Q1) => Place::Q2,
                        (Place::Full, x) if Place::QUARTERS.contains(&x) => Place::Q1,
                        (Place::Left, x) if Place::QUARTERS.contains(&x) => if x == Place::Q1 { Place::Q3 } else { Place::Q1 },
                        (Place::Right, x) if Place::QUARTERS.contains(&x) => if x == Place::Q2 { Place::Q4 } else { Place::Q2 },
                        (q, _) => q,
                    };
                }
                t.places.retain(|(_, q)| *q == Place::Background || !p.overlaps(*q));
                t.places.push((session, p));
            }
        }
        log(format!("panel: '{}' on {}: {}", s.source, t.name, place.map_or("off", Place::name)));
        self.plan(&mut st);
        Ok(())
    }

    /// A sender connected again (a restarted share): the new session takes the old one's places.
    pub fn replace(&self, old: u64, new: u64) {
        let mut st = self.state.lock().unwrap();
        for t in st.targets.iter_mut() {
            if t.seen.contains(&old) {
                t.seen.insert(new);
            }
            for (id, _) in t.places.iter_mut().filter(|(id, _)| *id == old) {
                *id = new;
            }
        }
    }

    /// A running source turns background or tile (share "mode"). Call after the hub's flag changed.
    /// A tile takes a free place, on a full target it stays background; one the panel took off stays off.
    pub fn set_background(&self, session: u64, background: bool) {
        let mut st = self.state.lock().unwrap();
        for t in st.targets.iter_mut() {
            let Some(i) = t.places.iter().position(|(id, _)| *id == session) else { continue };
            if background {
                t.places[i].1 = Place::Background;
                reflow(&mut t.places);
            } else if t.places[i].1 == Place::Background {
                t.places.remove(i);
                let place = auto_place(&mut t.places).unwrap_or(Place::Background);
                t.places.push((session, place));
            }
        }
        self.plan(&mut st);
    }

    /// Panel: does this output get presentations without targets (Win+K)?
    pub fn set_default(&self, id: &str, on: bool) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        let t = st.targets.iter_mut().find(|t| t.id == id).ok_or("Dieses Gerät ist nicht mehr da")?;
        t.default = on;
        log(format!("panel: '{}' {} presentations without a target", t.name, if on { "gets" } else { "no longer gets" }));
        st.chosen.insert(id.to_string(), on);
        self.save(&st);
        self.plan(&mut st);
        Ok(())
    }

    /// The outputs a session is on.
    pub fn targets_of(&self, s: &SessionInfo) -> Vec<String> {
        self.state.lock().unwrap().targets.iter().filter(|t| t.places.iter().any(|(id, _)| *id == s.id)).map(|t| t.id.clone()).collect()
    }

    /// Sessions on the outputs in `targets` (None: the default ones) that are full (four in front);
    /// empty if a new foreground source still gets a place everywhere.
    pub fn full(&self, targets: &Option<Vec<String>>) -> Vec<u64> {
        let st = self.state.lock().unwrap();
        let wanted = |t: &&Target| targets.as_ref().map_or(t.default, |l| l.contains(&t.id));
        let mut ids: Vec<u64> = st.targets.iter().filter(wanted)
            .filter(|t| auto_place(&mut t.places.clone()).is_none())
            .flat_map(|t| t.places.iter().filter(|(_, p)| *p != Place::Background).map(|(id, _)| *id))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// For the panel and GET /api/outputs.
    pub fn status(&self) -> Value {
        let sessions = self.hub.sessions();
        let mut st = self.state.lock().unwrap();
        prune(&mut st);
        st.targets
            .iter()
            .map(|t| {
                let state = t.out.state();
                let showing: Vec<Value> = t.show.iter()
                    .filter_map(|(id, p)| sessions.iter().find(|s| s.id == *id).map(|s| (s, p)))
                    .map(|(s, p)| json!({"id": s.id, "name": s.source, "background": s.background, "place": p.name()}))
                    .collect();
                let places: Vec<Value> = t.places.iter().map(|(id, p)| json!({"id": id, "place": p.name()})).collect();
                json!({"id": t.id, "name": t.name, "kind": t.kind(), "address": t.address(),
                       "connected": matches!(state.as_str(), "Präsentation" | "Wartebild"),
                       "default": t.default, "standby": t.standby, "state": state, "showing": showing, "places": places})
            })
            .collect()
    }

    /// For the panel: clients that check in but are not allowed (yet).
    pub fn waiting(&self) -> Value {
        let mut st = self.state.lock().unwrap();
        prune(&mut st);
        let mut list: Vec<Value> = st.waiting.iter()
            .map(|(id, (ip, c, _))| json!({"id": id, "name": c.name, "address": ip.to_string(), "blocked": st.clients.get(id) == Some(&false)}))
            .collect();
        list.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        Value::Array(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn session(hub: &Hub, name: &str, targets: Option<&[&str]>, background: bool) -> u64 {
        let info = SessionInfo {
            id: 0, source: name.into(), ip: String::new(), playing: true, started: Instant::now(), frames: 0,
            video: String::new(), targets: targets.map(|l| l.iter().map(|s| s.to_string()).collect()), background,
        };
        hub.begin_session(info, Arc::new(AtomicBool::new(false)))
    }

    fn template() -> Settings {
        Settings {
            host: String::new(), stream_host: String::new(), width: 1280, height: 720, name: "Test".into(),
            select_input: false, standby: Arc::new(Mutex::new(None)), label: String::new(),
        }
    }

    #[test]
    fn sources_get_places_like_presenters() {
        let hub = Hub::new("none");
        let o = Outputs::new(hub.clone(), template(), 30, None, None);
        let ip: IpAddr = "127.0.0.2".parse().unwrap();
        let tv = |name: &str| CheckIn { id: "tv".into(), name: name.into(), standby: false, default: false };
        assert_eq!(o.client_seen(ip, tv("TV")), Ok(None)); // waits for approval
        assert!(o.status().as_array().unwrap().is_empty());
        o.allow_client("tv", true).unwrap();
        assert_eq!(o.client_seen(ip, tv("TV")), Ok(Some(false)));
        assert!(o.client_seen("127.0.0.3".parse().unwrap(), tv("TV")).is_err()); // id taken
        assert!(o.client_seen(ip, CheckIn { id: "Projector".into(), ..tv("x") }).is_err());

        let places = |o: &Outputs| -> Vec<(u64, String)> {
            o.status()[0]["places"].as_array().unwrap().iter()
                .map(|p| (p["id"].as_u64().unwrap(), p["place"].as_str().unwrap().to_string())).collect()
        };
        let are = |list: &[(u64, &str)]| -> Vec<(u64, String)> { list.iter().map(|(i, p)| (*i, p.to_string())).collect() };
        let lyrics = session(&hub, "Lyrics", Some(&["tv"]), true);
        let laptop = session(&hub, "Laptop", None, false); // Win+K: default outputs only, the TV is none
        o.refresh();
        assert_eq!(places(&o), are(&[(lyrics, "background")]));
        assert_eq!(o.status()[0]["showing"][0]["name"], "Lyrics");
        let pult = session(&hub, "Pult-PC", Some(&["tv"]), false);
        o.refresh();
        assert_eq!(places(&o), are(&[(lyrics, "background"), (pult, "full")]));
        assert_eq!(o.status()[0]["showing"][0]["name"], "Pult-PC"); // the background steps aside

        o.set_default("tv", true).unwrap(); // only new sources come
        let second = session(&hub, "Laptop 2", None, false);
        o.refresh();
        assert_eq!(places(&o), are(&[(lyrics, "background"), (pult, "left"), (second, "right")]));
        assert_eq!(o.targets_of(&hub.session(second).unwrap()), ["tv"]);
        assert!(o.targets_of(&hub.session(laptop).unwrap()).is_empty());
        let third = session(&hub, "Laptop 3", None, false);
        let fourth = session(&hub, "Laptop 4", None, false);
        o.refresh();
        assert_eq!(places(&o), are(&[(lyrics, "background"), (pult, "q1"), (second, "q2"), (third, "q3"), (fourth, "q4")]));
        assert_eq!(o.full(&Some(vec!["tv".into()])), [pult, second, third, fourth]);
        let fifth = session(&hub, "Laptop 5", None, false);
        o.refresh();
        assert!(o.targets_of(&hub.session(fifth).unwrap()).is_empty()); // no room

        // the panel moves them around; whoever is in the way is taken off
        o.set_place(laptop, "tv", Some(Place::Full)).unwrap();
        assert_eq!(places(&o), are(&[(lyrics, "background"), (laptop, "full")]));
        o.set_place(pult, "tv", Some(Place::Left)).unwrap();
        assert_eq!(places(&o), are(&[(lyrics, "background"), (laptop, "right"), (pult, "left")])); // makes room
        o.set_place(second, "tv", Some(Place::Q4)).unwrap();
        assert_eq!(places(&o), are(&[(lyrics, "background"), (laptop, "q2"), (pult, "q1"), (second, "q4")]));
        o.set_place(third, "tv", Some(Place::Left)).unwrap(); // in the way of the two on the left
        assert_eq!(places(&o), are(&[(lyrics, "background"), (laptop, "q2"), (second, "q4"), (third, "left")]));
        o.set_place(laptop, "tv", None).unwrap();
        hub.end_session(third);
        o.refresh();
        assert_eq!(places(&o), are(&[(lyrics, "background"), (second, "full")])); // alone: full screen
        o.set_place(second, "tv", None).unwrap();
        o.refresh();
        assert_eq!(places(&o), are(&[(lyrics, "background")])); // taken off stays off
        assert!(o.set_place(second, "nirgends", Some(Place::Full)).is_err());

        // a sender that connects again keeps its place
        o.set_place(fourth, "tv", Some(Place::Right)).unwrap();
        let again = session(&hub, "Laptop 4", None, false);
        o.replace(fourth, again);
        hub.end_session(fourth);
        o.refresh();
        assert_eq!(places(&o), are(&[(lyrics, "background"), (again, "right")]));

        // a running source turns tile and back (share "mode"), without a new connection
        hub.update_session(lyrics, |s| s.background = false);
        o.set_background(lyrics, false);
        assert_eq!(places(&o), are(&[(again, "right"), (lyrics, "left")]));
        hub.update_session(lyrics, |s| s.background = true);
        o.set_background(lyrics, true);
        assert_eq!(places(&o), are(&[(again, "full"), (lyrics, "background")]));
        for id in [lyrics, laptop, second, fifth, again] {
            hub.end_session(id);
        }
        o.refresh();
        assert!(places(&o).is_empty());
        assert!(o.status()[0]["showing"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_new_win_k_session_comes_after_panel_moves() {
        let hub = Hub::new("none");
        let o = Outputs::new(hub.clone(), template(), 30, None, None);
        for (id, ip, default) in [("tv", "127.0.0.2", false), ("beamer", "127.0.0.3", true)] {
            let c = CheckIn { id: id.into(), name: id.into(), standby: false, default };
            o.client_seen(ip.parse().unwrap(), c.clone()).unwrap();
            o.allow_client(id, true).unwrap();
            o.client_seen(ip.parse().unwrap(), c).unwrap();
        }
        let on = |o: &Outputs, target: &str| -> Vec<(u64, String)> {
            o.status().as_array().unwrap().iter().find(|t| t["id"] == target).unwrap()["places"].as_array().unwrap().iter()
                .map(|p| (p["id"].as_u64().unwrap(), p["place"].as_str().unwrap().to_string())).collect()
        };
        let rack = session(&hub, "Rack-PC", Some(&["tv"]), false);
        let yoga = session(&hub, "YOGA", None, false);
        o.refresh();
        assert_eq!(on(&o, "beamer"), [(yoga, "full".to_string())]);
        o.set_place(yoga, "tv", Some(Place::Left)).unwrap();
        o.set_place(rack, "beamer", Some(Place::Right)).unwrap();
        o.set_place(yoga, "tv", None).unwrap();
        o.set_place(rack, "beamer", None).unwrap();
        hub.end_session(yoga);
        o.refresh();
        assert!(on(&o, "beamer").is_empty());
        let again = session(&hub, "YOGA", None, false);
        o.refresh();
        assert_eq!(on(&o, "beamer"), [(again, "full".to_string())]);
    }

    #[test]
    fn auto_places_and_reflow() {
        use Place::*;
        let mut p = vec![(1, Full)];
        assert_eq!(auto_place(&mut p), Some(Right));
        assert_eq!(p, [(1, Left)]);
        let mut p = vec![(1, Left), (2, Q2)]; // set by hand: left half and a quarter
        assert_eq!(auto_place(&mut p), Some(Q3));
        assert_eq!(p, [(1, Q1), (2, Q2)]);
        let mut p = vec![(1, Q1), (2, Q2), (3, Q3), (4, Q4)];
        assert_eq!(auto_place(&mut p), None);
        assert_eq!(p[0], (1, Q1)); // nothing moved
        let mut p = vec![(1, Q4), (9, Background), (2, Q1)];
        reflow(&mut p);
        assert_eq!(p, [(1, Right), (9, Background), (2, Left)]);
        assert!(Left.overlaps(Q1) && Left.overlaps(Q3) && !Left.overlaps(Right) && !Left.overlaps(Q4) && Full.overlaps(Q4));
        assert_eq!(Right.rect(1280, 720), (640, 180, 640, 360));
        assert_eq!(Place::parse("q3"), Some(Q3));
    }

    #[test]
    fn targets_are_saved() {
        let path = std::env::temp_dir().join(format!("acermiracast-outputs-{}.json", std::process::id()));
        let _ = fs::remove_file(&path);
        let hub = Hub::new("none");
        let o = Outputs::new(hub.clone(), template(), 30, None, Some(path.clone()));
        let ip: IpAddr = "127.0.0.4".parse().unwrap();
        let pc = CheckIn { id: "pc".into(), name: "PC".into(), standby: false, default: true };
        assert_eq!(o.client_seen(ip, pc.clone()), Ok(None));
        assert_eq!(o.waiting()[0]["id"], "pc");
        o.allow_client("pc", false).unwrap();
        assert!(o.client_seen(ip, pc.clone()).is_err());
        assert_eq!(o.waiting()[0]["blocked"], true);

        assert_eq!(o.add_device("Beamer Saal", "127.0.0.5", false, false), Ok("beamer-saal".into()));
        assert_eq!(o.add_device("Beamer Saal", "127.0.0.6", false, false), Ok("beamer-saal-2".into()));
        assert!(o.add_device("Noch einer", "127.0.0.5", false, false).is_err()); // address taken
        assert!(o.add_device("Kaputt", "10.0.0.1; rm", false, false).is_err());
        assert!(o.client_seen(ip, CheckIn { id: "beamer-saal".into(), ..pc.clone() }).is_err()); // id of a device
        o.set_default("beamer-saal", true).unwrap();
        o.remove("beamer-saal-2").unwrap();
        drop(o);

        let o = Outputs::new(hub, template(), 30, None, Some(path.clone()));
        let st = o.status();
        assert_eq!(st.as_array().unwrap().len(), 1);
        assert_eq!((st[0]["id"].as_str(), st[0]["kind"].as_str(), st[0]["default"].as_bool()), (Some("beamer-saal"), Some("device"), Some(true)));
        assert!(o.client_seen(ip, pc.clone()).is_err()); // still turned away
        o.allow_client("pc", true).unwrap();
        assert_eq!(o.status().as_array().unwrap().len(), 2);
        o.remove("pc").unwrap();
        assert_eq!(o.client_seen(ip, pc), Ok(None)); // forgotten: waits again
        assert!(o.remove("projector").is_err());
        let _ = fs::remove_file(&path);
    }
}
