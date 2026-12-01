//! State shared between the session, the picture outputs and the web panel.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::audio::AudioSink;

pub fn log(text: impl AsRef<str>) {
    println!("{}", text.as_ref());
}

/// One presentation: a Win+K session or a sender on /api/share.
#[derive(Clone)]
pub struct SessionInfo {
    pub id: u64,
    pub source: String,
    pub ip: String,
    pub playing: bool,
    pub started: Instant,
    pub frames: u64,
    pub video: String,
    /// output ids (outputs.rs); None = the default outputs
    pub targets: Option<Vec<String>>,
    /// shown on an output only while nobody else presents there
    pub background: bool,
}

/// Another presenter (EZCast / eDisplay app) who asks the projector for the screen; the
/// projector asks us, the current host, to allow or deny.
#[derive(Clone)]
pub struct Guest {
    pub name: String,
    pub ip: String,
    pub fullscreen: bool,
}

struct Entry {
    info: SessionInfo,
    /// set to end the session (from the panel, or taken over)
    stop: Arc<AtomicBool>,
    /// newest preview JPEG and its serial number
    frame: (u64, Option<Arc<Vec<u8>>>),
}

pub struct Hub {
    guests: Mutex<Vec<Guest>>,
    /// running presentations, oldest first
    sessions: Mutex<Vec<Entry>>,
    /// a new preview frame, or a session ended
    cond: Condvar,
    next_id: AtomicU64,
    /// Raised by a picture output that needs a key frame; every running source compares it with
    /// the value it saw last and asks its sender for one.
    idr: AtomicU64,
    /// sound of the running sessions
    pub audio: AudioSink,
}

impl Hub {
    pub fn new(audio_target: &str) -> Arc<Hub> {
        Arc::new(Hub {
            guests: Mutex::new(Vec::new()),
            sessions: Mutex::new(Vec::new()),
            cond: Condvar::new(),
            next_id: AtomicU64::new(1),
            idr: AtomicU64::new(0),
            audio: AudioSink::new(audio_target),
        })
    }

    // -- preview frames (JPEG) for the panel ---------------------------------------------------
    pub fn publish(&self, id: u64, jpeg: Vec<u8>) {
        let mut g = self.sessions.lock().unwrap();
        if let Some(e) = g.iter_mut().find(|e| e.info.id == id) {
            e.frame = (e.frame.0 + 1, Some(Arc::new(jpeg)));
            e.info.frames += 1;
            self.cond.notify_all();
        }
    }

    /// Newest frame of session `id` (None: the oldest session) once its serial differs from
    /// `last`, or after `timeout`; None once that session is gone.
    pub fn wait_frame(&self, id: Option<u64>, last: u64, timeout: Duration) -> Option<(u64, Option<Arc<Vec<u8>>>)> {
        let pick = |g: &Vec<Entry>| g.iter().find(|e| id.is_none_or(|id| e.info.id == id)).map(|e| e.frame.clone());
        let mut g = self.sessions.lock().unwrap();
        if !pick(&g).is_some_and(|f| f.0 != last) {
            g = self.cond.wait_timeout(g, timeout).unwrap().0;
        }
        pick(&g)
    }

    // -- sessions -------------------------------------------------------------------------------
    pub fn sessions(&self) -> Vec<SessionInfo> {
        self.sessions.lock().unwrap().iter().map(|e| e.info.clone()).collect()
    }

    pub fn session(&self, id: u64) -> Option<SessionInfo> {
        self.sessions.lock().unwrap().iter().find(|e| e.info.id == id).map(|e| e.info.clone())
    }

    /// Adds a session (its id is filled in) and returns its id; `stop` is set to end it.
    pub fn begin_session(&self, mut info: SessionInfo, stop: Arc<AtomicBool>) -> u64 {
        info.id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = info.id;
        self.sessions.lock().unwrap().push(Entry { info, stop, frame: (0, None) });
        id
    }

    pub fn end_session(&self, id: u64) {
        self.sessions.lock().unwrap().retain(|e| e.info.id != id);
        self.cond.notify_all();
    }

    /// Asks a session to end; false if it does not run.
    pub fn stop_session(&self, id: u64) -> bool {
        let g = self.sessions.lock().unwrap();
        g.iter().find(|e| e.info.id == id).map(|e| e.stop.store(true, Ordering::Relaxed)).is_some()
    }

    pub fn update_session(&self, id: u64, f: impl FnOnce(&mut SessionInfo)) {
        if let Some(e) = self.sessions.lock().unwrap().iter_mut().find(|e| e.info.id == id) {
            f(&mut e.info);
        }
    }

    // -- presenters waiting for the projector -------------------------------------------------
    pub fn guest_asks(&self, guest: Guest) {
        let mut g = self.guests.lock().unwrap();
        g.retain(|x| x.ip != guest.ip);
        g.push(guest);
    }

    pub fn guest_gone(&self, ip: &str) {
        self.guests.lock().unwrap().retain(|x| x.ip != ip);
    }

    pub fn guests(&self) -> Vec<Guest> {
        self.guests.lock().unwrap().clone()
    }

    pub fn request_idr(&self) {
        self.idr.fetch_add(1, Ordering::Relaxed);
    }

    /// Compare with the value seen last: a change means some output wants a key frame.
    pub fn idr(&self) -> u64 {
        self.idr.load(Ordering::Relaxed)
    }
}
