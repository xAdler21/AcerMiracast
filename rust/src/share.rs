//! Screen sharing from the panel, or from a program: the browser captures the screen
//! (getDisplayMedia), encodes H.264 Constrained Baseline in the configured picture size itself (WebCodecs) and sends it
//! over a WebSocket on the panel's port (GET /api/share). The access units go to the outputs
//! unchanged, like the Win+K passthrough; sound goes to the shared audio sink.
//!
//! Messages from the sender:
//!   text   {"type":"hello","name":"Pult-PC","targets":["tv"],"background":false,"takeover":false}
//!          first message. targets: output ids (outputs.rs), without them the default outputs.
//!          background: shown only where nobody else presents. takeover: end the presentations
//!          on outputs that are full (four side by side) instead of answering "busy".
//!   text   {"type":"mode","background":true} later: turn background or tile on the same stream.
//!          Answered with {"type":"mode","background":<now>}; a tile on a full output gets "busy"
//!          first and stays background.
//!   binary 0x01 flags(1: key frame) pts_us(u64 BE) | H.264 access unit (Annex B)
//!   binary 0x02 channels(u8) pts_us(u64 BE) rate(u32 BE) | PCM s16 little endian, interleaved
//! Messages to the browser (text):
//!   {"type":"started","id":7}  {"type":"busy","by":"..."}  {"type":"key"}  {"type":"ended","reason":"..."}

use std::io::{self, BufReader, Write};
use std::net::{IpAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::outputs::Outputs;
use crate::hub::{Hub, SessionInfo, log};
use crate::media::{Pipeline, VideoSize};
use crate::ws::{self, Message};

pub struct ShareOptions {
    pub video: VideoSize,
    pub preview: Option<(u32, u32)>,
}

const MAX_MESSAGE: usize = 4 * 1024 * 1024;

pub fn serve(mut stream: TcpStream, mut reader: BufReader<TcpStream>, key: &str, peer: IpAddr,
             hub: Arc<Hub>, output: Option<Outputs>, o: &ShareOptions) -> io::Result<()> {
    ws::handshake(&mut stream, key)?;
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    reader.get_ref().set_read_timeout(Some(Duration::from_millis(250)))?;
    let mut frames = ws::Reader::new(MAX_MESSAGE);

    // hello
    let deadline = Instant::now() + Duration::from_secs(10);
    let hello: Value = loop {
        match frames.read(&mut reader)? {
            Some(Message::Text(t)) => break serde_json::from_str(&t).unwrap_or(Value::Null),
            Some(Message::Close) => return Ok(()),
            _ if Instant::now() > deadline => return Ok(()),
            _ => {}
        }
    };
    if hello["type"] != "hello" {
        return ws::write(&mut stream, 0x8, &[]);
    }
    let name: String = hello["name"].as_str().unwrap_or("").chars()
        .filter(|c| !c.is_control()).take(40).collect::<String>().trim().to_string();
    let name = if name.is_empty() { "Browser".to_string() } else { name };

    let targets: Option<Vec<String>> = hello["targets"].as_array()
        .map(|list| list.iter().filter_map(Value::as_str).take(16).map(|t| t.chars().take(32).collect()).collect());
    let background = hello["background"] == true;

    // an output that already shows four sources: "busy", or end them if the sender agreed
    let full = match (&output, background) {
        (Some(o), false) => o.full(&targets),
        _ => Vec::new(),
    };
    if !full.is_empty() {
        let by: Vec<String> = full.iter().filter_map(|id| hub.session(*id)).map(|s| s.source).collect();
        if hello["takeover"] != true {
            return ws::text(&mut stream, &json!({"type": "busy", "by": by.join(", ")}).to_string());
        }
        log(format!("share: '{name}' ({peer}) takes over from {}", by.join(", ")));
        full.iter().for_each(|id| { hub.stop_session(*id); });
        let until = Instant::now() + Duration::from_secs(8);
        while full.iter().any(|id| hub.session(*id).is_some()) {
            if Instant::now() > until {
                return ws::text(&mut stream, &json!({"type": "busy", "by": by.join(", ")}).to_string());
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let info = SessionInfo {
        // playing once video comes: a connection that only looks in does not change the outputs
        id: 0, source: name.clone(), ip: format!("{peer} (geteilt)"), playing: false, started: Instant::now(),
        frames: 0, video: "direkt vom Sender".into(), targets, background,
    };
    let id = hub.begin_session(info, stop.clone());
    if let Some(o) = &output {
        o.refresh();
    }
    log(format!("share: '{name}' from {peer} started{}", if background { " (background)" } else { "" }));
    let result = run(id, &mut stream, &mut reader, &mut frames, &hub, output.clone(), o, &stop);
    let reason = match &result {
        Ok(r) => r.to_string(),
        Err(e) => format!("Verbindung verloren: {e}"),
    };
    let _ = ws::text(&mut stream, &json!({"type": "ended", "reason": reason}).to_string());
    let _ = ws::write(&mut stream, 0x8, &[]);
    hub.end_session(id);
    if let Some(o) = &output {
        o.refresh();
    }
    log(format!("share: '{name}' ended ({reason})"));
    Ok(())
}

/// Runs the shared session; Ok(reason it ended).
fn run(id: u64, stream: &mut TcpStream, reader: &mut BufReader<TcpStream>, frames: &mut ws::Reader, hub: &Arc<Hub>,
       output: Option<Outputs>, o: &ShareOptions, stop: &AtomicBool) -> io::Result<&'static str> {
    ws::text(stream, &json!({"type": "started", "id": id}).to_string())?;
    let mut pipeline = Pipeline::new_h264(id, hub.clone(), output.clone(), &o.video, o.preview);
    let mut last_message = Instant::now();
    let mut ping_at = Instant::now() + Duration::from_secs(5);
    let mut alive_at = Instant::now();
    let mut got_video = false;
    let mut idr_seen = hub.idr();
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok("Beendet am Panel oder von jemand anderem übernommen");
        }
        if hub.idr() != idr_seen {
            idr_seen = hub.idr();
            ws::text(stream, &json!({"type": "key"}).to_string())?;
        }
        let now = Instant::now();
        if now >= ping_at {
            ping_at = now + Duration::from_secs(5);
            ws::write(stream, 0x9, b"p")?;
        }
        if got_video && now >= alive_at {
            alive_at = now + Duration::from_secs(1);
            if let Some(out) = &output {
                out.alive(id);
            }
        }
        if last_message.elapsed() > Duration::from_secs(20) {
            return Ok("Der Browser antwortet nicht mehr");
        }
        let Some(msg) = frames.read(reader)? else { continue };
        last_message = Instant::now();
        match msg {
            Message::Binary(mut b) if b.len() > 10 && b[0] == 1 => {
                if !got_video {
                    got_video = true;
                    // the same sender connected again (a restarted share): this one takes the old one's place
                    if let Some(me) = hub.session(id) {
                        for old in hub.sessions().iter().filter(|s| s.id != id && s.source == me.source && s.ip == me.ip) {
                            log(format!("share: '{}' connected again, the new connection replaces the old one", me.source));
                            if let Some(out) = &output {
                                out.replace(old.id, id);
                            }
                            hub.stop_session(old.id);
                        }
                    }
                    hub.update_session(id, |s| s.playing = true);
                    if let Some(out) = &output {
                        out.refresh();
                    }
                }
                pipeline.feed_h264(&mut b[10..]);
            }
            Message::Binary(b) if b.len() > 14 && b[0] == 2 => {
                let channels = b[1].max(1) as u16;
                let pts = u64::from_be_bytes(b[2..10].try_into().unwrap());
                let rate = u32::from_be_bytes(b[10..14].try_into().unwrap());
                let samples: Vec<i16> = b[14..].chunks_exact(2).map(|x| i16::from_le_bytes([x[0], x[1]])).collect();
                hub.audio.push("Bildschirm teilen", Some(pts), rate, channels, &samples);
            }
            Message::Text(t) => {
                let m: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                if m["type"] == "mode" && m["background"].is_boolean() {
                    let background = m["background"] == true;
                    let me = hub.session(id).ok_or_else(|| io::Error::other("session gone"))?;
                    let full = match (&output, background) {
                        (Some(out), false) if me.background => out.full(&me.targets),
                        _ => Vec::new(),
                    };
                    if !full.is_empty() {
                        let by: Vec<String> = full.iter().filter_map(|i| hub.session(*i)).map(|s| s.source).collect();
                        ws::text(stream, &json!({"type": "busy", "by": by.join(", ")}).to_string())?;
                    } else if background != me.background {
                        hub.update_session(id, |s| s.background = background);
                        if let Some(out) = &output {
                            out.set_background(id, background);
                        }
                        log(format!("share: '{}' is now {}", me.source, if background { "background" } else { "a tile" }));
                    }
                    let now = hub.session(id).is_some_and(|s| s.background);
                    ws::text(stream, &json!({"type": "mode", "background": now}).to_string())?;
                }
            }
            Message::Ping(p) => ws::write(stream, 0xA, &p)?,
            Message::Close => return Ok("Teilen beendet"),
            _ => {}
        }
        stream.flush()?;
    }
}
