//! Where the pictures go: the streaming targets ("outputs"). Every target speaks the projector's
//! protocol and is driven by ezdisplay.rs:
//!   - the projector from the configuration;
//!   - devices added in the panel by address (another Acer or EZCast projector, an EZCast dongle,
//!     a PC with acermiracast-client that does not check in);
//!   - PCs running acermiracast-client, which check in every 10 s (POST /api/client) from their
//!     address. A client nobody has allowed yet waits in the panel and gets no picture; allowed
//!     and turned-away ids are saved. A client that stops checking in is dropped after
//!     CLIENT_TIMEOUT.
//! Every presentation (hub.rs) has targets: a list of output ids, or None for the outputs marked
//! "default" (Win+K, senders without targets). What an output shows:
//!   - up to MAX_SPLIT foreground presentations, oldest first: one is passed through unchanged,
//!     more are put side by side here (compose.rs), like the projector's own split;
//!   - else the newest background presentation;
//!   - else its standby picture, or nothing (the client then closes its window).
//! The projector's own split cannot be used: it tells presenters apart by their IP address, and
//! every stream from here comes from the same address.
//! Devices, the clients' approval and the "default" switches are saved in `store` (JSON) when
//! there is one (systemd StateDirectory).

use std::collections::HashMap;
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
/// presentations side by side on one output (the projector's split goes up to quarters)
pub const MAX_SPLIT: usize = 4;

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
    /// the sessions on it, in their places
    show: Vec<u64>,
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
                client: None, device: None, out, show: Vec::new(), mix: None,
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
            out: self.output(host, format!("device {id}"), standby), show: Vec::new(), mix: None,
        }
    }

    fn client_target(&self, st: &State, ip: IpAddr, c: CheckIn) -> Target {
        let default = st.chosen.get(&c.id).copied().unwrap_or(c.default);
        log(format!("client '{}' ({}) at {ip} is an output", c.id, c.name));
        Target {
            id: c.id.clone(), name: c.name.clone(), default, standby: c.standby, device: None,
            out: self.output(&ip.to_string(), format!("client {}", c.id), c.standby),
            client: Some((ip, c, Instant::now())), show: Vec::new(), mix: None,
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
        for t in self.state.lock().unwrap().targets.iter().filter(|t| t.show.contains(&id)) {
            match &t.mix {
                Some(mix) => mix.feed(id, &unit),
                None => t.out.send_video(unit.clone(), key),
            }
        }
    }

    /// The session's sender is there but sends nothing new (a still shared screen).
    pub fn alive(&self, id: u64) {
        for t in self.state.lock().unwrap().targets.iter().filter(|t| t.show == [id]) {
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
        for t in st.targets.iter_mut() {
            let mine: Vec<&SessionInfo> = sessions.iter().filter(|s| t.wants(s)).collect();
            let mut show: Vec<u64> = mine.iter().filter(|s| !s.background).map(|s| s.id).take(MAX_SPLIT).collect();
            if show.is_empty() {
                show.extend(mine.iter().rev().find(|s| s.background).map(|s| s.id));
            }
            if show == t.show {
                continue;
            }
            t.mix = None;
            if show.len() > 1 {
                match Compositor::start(&show, t.out.clone(), self.template.width, self.template.height, self.fps) {
                    Ok(mix) => t.mix = Some(mix),
                    Err(e) => {
                        log(format!("{}: no split screen ({e}), showing only the first presentation", t.name));
                        show.truncate(1);
                    }
                }
            }
            let names: Vec<&str> = show.iter().filter_map(|id| sessions.iter().find(|s| s.id == *id)).map(|s| s.source.as_str()).collect();
            log(format!("{}: shows {}", t.name, if names.is_empty() { "nothing".to_string() } else { names.join(", ") }));
            if show.is_empty() {
                t.out.session_ended();
            } else {
                t.out.restart();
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

    /// The outputs a session goes to.
    pub fn targets_of(&self, s: &SessionInfo) -> Vec<String> {
        self.state.lock().unwrap().targets.iter().filter(|t| t.wants(s)).map(|t| t.id.clone()).collect()
    }

    /// Sessions on the outputs in `targets` (None: the default ones) that already show MAX_SPLIT
    /// presentations; empty if a new foreground presentation still fits everywhere.
    pub fn full(&self, targets: &Option<Vec<String>>) -> Vec<u64> {
        let st = self.state.lock().unwrap();
        let wanted = |t: &&Target| targets.as_ref().map_or(t.default, |l| l.contains(&t.id));
        let mut ids: Vec<u64> = st.targets.iter().filter(wanted).filter(|t| t.show.len() >= MAX_SPLIT).flat_map(|t| t.show.clone()).collect();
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
                    .filter_map(|id| sessions.iter().find(|s| s.id == *id))
                    .map(|s| json!({"id": s.id, "name": s.source, "background": s.background}))
                    .collect();
                json!({"id": t.id, "name": t.name, "kind": t.kind(), "address": t.address(),
                       "connected": matches!(state.as_str(), "Präsentation" | "Wartebild"),
                       "default": t.default, "standby": t.standby, "state": state, "showing": showing})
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
    fn presentations_go_where_they_are_sent() {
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

        let shows = |o: &Outputs| o.status()[0]["showing"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        let lyrics = session(&hub, "Lyrics", Some(&["tv"]), true);
        let laptop = session(&hub, "Laptop", None, false); // Win+K: default outputs only
        o.refresh();
        assert_eq!(shows(&o), ["Lyrics"]);
        let pult = session(&hub, "Pult-PC", Some(&["tv"]), false);
        o.refresh();
        assert_eq!(shows(&o), ["Pult-PC"]); // the background sender steps aside
        o.set_default("tv", true).unwrap();
        // two in front: split screen (needs ffmpeg) or, without it, the first one
        assert!(shows(&o).starts_with(&["Laptop".to_string()]));
        assert_eq!(o.targets_of(&hub.session(laptop).unwrap()), ["tv"]);
        assert!(o.full(&Some(vec!["tv".into()])).is_empty());
        hub.end_session(pult);
        hub.end_session(laptop);
        o.refresh();
        assert_eq!(shows(&o), ["Lyrics"]);
        hub.end_session(lyrics);
        o.refresh();
        assert!(shows(&o).is_empty());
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
