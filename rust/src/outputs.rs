//! Where the pictures go. Outputs are the projector and PCs running acermiracast-client, which
//! answers exactly like the projector (ezdisplay.rs). Every presentation (hub.rs) has targets: a
//! list of output ids, or None for the outputs marked "default" (Win+K, senders without targets).
//! What an output shows:
//!   - up to MAX_SPLIT foreground presentations, oldest first: one is passed through unchanged,
//!     more are put side by side here (compose.rs), like the projector's own split;
//!   - else the newest background presentation;
//!   - else its standby picture, or nothing (the client then closes its window).
//! The projector's own split cannot be used: it tells presenters apart by their IP address, and
//! every stream from here comes from the same address.
//!
//! A client checks in every 10 s (POST /api/client) with its id; its address is the one it
//! checked in from. A client that stops checking in is dropped after CLIENT_TIMEOUT.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::compose::Compositor;
use crate::ezdisplay::{Output, Settings};
use crate::hub::{Hub, SessionInfo, log};

const CLIENT_TIMEOUT: Duration = Duration::from_secs(35);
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
    /// "projector" or the id the client sent
    id: String,
    name: String,
    /// gets presentations without targets; switched in the panel
    default: bool,
    standby: bool,
    /// the client's address and what it asked for; None for the projector (never dropped)
    client: Option<(IpAddr, CheckIn, Instant)>,
    out: Output,
    /// the sessions on it, in their places
    show: Vec<u64>,
    mix: Option<Compositor>,
}

impl Target {
    fn wants(&self, s: &SessionInfo) -> bool {
        s.targets.as_ref().map_or(self.default, |list| list.contains(&self.id))
    }
}

struct State {
    targets: Vec<Target>,
    /// default on/off chosen in the panel, kept while a client is away
    // shortcut: kept in memory only, a restart of the server goes back to what each client asks for
    chosen: HashMap<String, bool>,
}

/// Every clone works on the same outputs.
#[derive(Clone)]
pub struct Outputs {
    hub: Arc<Hub>,
    /// settings for new clients: picture size, room name, standby picture
    template: Settings,
    fps: u32,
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
}

fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len()) && id != "projector" && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl Outputs {
    /// `projector`: its name, handle and whether it has a standby picture.
    pub fn new(hub: Arc<Hub>, template: Settings, fps: u32, projector: Option<(String, Output, bool)>) -> Outputs {
        let targets = projector
            .into_iter()
            .map(|(name, out, standby)| Target {
                id: "projector".into(), name, default: true, standby, client: None, out, show: Vec::new(), mix: None,
            })
            .collect();
        Outputs { hub, template, fps, state: Arc::new(Mutex::new(State { targets, chosen: HashMap::new() })) }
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

    /// A client checked in from `ip`; Ok(whether it gets presentations without targets).
    pub fn client_seen(&self, ip: IpAddr, c: CheckIn) -> Result<bool, String> {
        if !valid_id(&c.id) {
            return Err("Ungültige ID (a-z, 0-9, -, höchstens 32 Zeichen, nicht \"projector\")".into());
        }
        let mut st = self.state.lock().unwrap();
        prune(&mut st);
        if let Some(i) = st.targets.iter().position(|t| t.id == c.id) {
            let t = &mut st.targets[i];
            let (addr, asked, seen) = t.client.as_mut().expect("only clients have other ids");
            if *addr != ip {
                return Err(format!("Die ID {} hat schon der Client an {addr}", c.id));
            }
            if *asked == c {
                *seen = Instant::now();
                return Ok(t.default);
            }
            // same client, started with other settings: set it up again
            st.chosen.remove(&c.id);
            st.targets.remove(i);
        }
        if st.targets.iter().filter(|t| t.client.is_some()).count() >= MAX_CLIENTS {
            return Err(format!("Schon {MAX_CLIENTS} Clients angemeldet"));
        }
        let default = st.chosen.get(&c.id).copied().unwrap_or(c.default);
        let settings = Settings {
            host: ip.to_string(),
            stream_host: ip.to_string(),
            select_input: false,
            label: format!("client {}", c.id),
            standby: if c.standby { self.template.standby.clone() } else { Arc::new(Mutex::new(None)) },
            ..self.template.clone()
        };
        log(format!("client '{}' ({}) at {ip} checked in", c.id, c.name));
        st.targets.push(Target {
            id: c.id.clone(), name: c.name.clone(), default, standby: c.standby,
            client: Some((ip, c, Instant::now())), out: Output::start(settings, self.hub.clone()),
            show: Vec::new(), mix: None,
        });
        self.plan(&mut st);
        Ok(default)
    }

    /// Panel: does this output get presentations without targets (Win+K)?
    pub fn set_default(&self, id: &str, on: bool) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        let t = st.targets.iter_mut().find(|t| t.id == id).ok_or("Dieses Gerät ist nicht mehr da")?;
        t.default = on;
        log(format!("panel: '{}' {} presentations without a target", t.name, if on { "gets" } else { "no longer gets" }));
        st.chosen.insert(id.to_string(), on);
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
                json!({"id": t.id, "name": t.name, "kind": if t.client.is_some() { "client" } else { "projector" },
                       "address": t.client.as_ref().map(|(ip, _, _)| ip.to_string()),
                       "connected": matches!(state.as_str(), "Präsentation" | "Wartebild"),
                       "default": t.default, "standby": t.standby, "state": state, "showing": showing})
            })
            .collect()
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

    #[test]
    fn presentations_go_where_they_are_sent() {
        let hub = Hub::new("none");
        let template = Settings {
            host: String::new(), stream_host: String::new(), width: 1280, height: 720, name: "Test".into(),
            select_input: false, standby: Arc::new(Mutex::new(None)), label: String::new(),
        };
        let o = Outputs::new(hub.clone(), template, 30, None);
        let ip: IpAddr = "127.0.0.2".parse().unwrap();
        let tv = |name: &str| CheckIn { id: "tv".into(), name: name.into(), standby: false, default: false };
        assert_eq!(o.client_seen(ip, tv("TV")), Ok(false));
        assert_eq!(o.client_seen(ip, tv("TV")), Ok(false));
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
}
