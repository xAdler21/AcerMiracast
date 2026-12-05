//! acermiracast-client: makes a PC one more "projector" for AcerMiracast. It answers exactly like
//! the Acer / EZCast Pro projector (control channel TCP 63630, UDP and TCP 2425; see control.rs,
//! ezdisplay.rs and examples/fake_projector.rs), so the server streams to it the same way, and
//! shows the picture with ffplay (part of ffmpeg). Every 10 s it checks in with the server
//! (POST /api/client): the server takes its address from that and lists it as an output with
//! the id given here; senders name that id as their target (outputs.rs).
//!
//!   acermiracast-client --server 10.21.0.232[:8445] [--id tv] [--name TV] [--fullscreen]
//!                       [--no-standby] [--default-off]
//!
//!   --id           output id for the senders' targets: a-z, 0-9, - (default: from the name)
//!   --no-standby   no standby picture: with nothing to show the window closes
//!   --default-off  Win+K and senders without targets do not come here (switchable in the panel)
//!
//! The server must reach TCP 63630 and 2425 and UDP 2425 of this PC. Picture only: the
//! projector protocol carries no sound. Closing the picture window ends the client.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::process::{Child, ChildStdin, Command, Stdio, exit};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes::Aes128;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, KeyIvInit};
use serde_json::{Value, json};

const CONTROL_PORT: u16 = 63630;
const PICTURE_PORT: u16 = 2425;
/// The session key the projector handed out in the capture: as it sends it (encrypted with the
/// fixed key of control.rs) and in plain. The encryption only hides the JSON, both keys are known.
const KEY_FIELD: &str = "LWH9MTzXhGlecLgnP3X2EaQZI40UEDM4eM8uP9XiGCs=";
const SESSION_KEY: &[u8; 16] = b"22E67o()TeiM\"N\\7";
/// Answer to the server's stream request: allowed, whole screen (as the projector answers);
/// little-endian words 1, 24, 6, 1, 1, 1, 1, 1.
const STREAM_ALLOWED: [u8; 32] = [1, 0, 0, 0, 24, 0, 0, 0, 6, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0];

struct Args {
    server: String,
    id: String,
    name: String,
    fullscreen: bool,
    standby: bool,
    default: bool,
}

fn usage() -> ! {
    eprintln!("acermiracast-client --server <Adresse des AcerMiracast-Servers>[:8445] [--id ID] [--name NAME] [--fullscreen] [--no-standby] [--default-off]");
    exit(2)
}

fn args() -> Args {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .map(|h| h.trim().to_string())
        .unwrap_or_default();
    let mut a = Args { server: String::new(), id: String::new(), name: host, fullscreen: false, standby: true, default: true };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--server" => a.server = it.next().unwrap_or_else(|| usage()),
            "--id" => a.id = it.next().unwrap_or_else(|| usage()),
            "--name" => a.name = it.next().unwrap_or_else(|| usage()),
            "--fullscreen" => a.fullscreen = true,
            "--no-standby" => a.standby = false,
            "--default-off" => a.default = false,
            _ => usage(),
        }
    }
    if a.server.is_empty() {
        usage();
    }
    if !a.server.contains(':') {
        a.server += ":8445";
    }
    a.name = a.name.replace(':', "");
    if a.name.is_empty() {
        a.name = "Client".into();
    }
    if a.id.is_empty() {
        a.id = id_from(&a.name);
    }
    a
}

/// "TV Wohnzimmer" -> "tv-wohnzimmer"
fn id_from(name: &str) -> String {
    let id: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let id: String = id.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-").chars().take(32).collect();
    if id.is_empty() { "client".into() } else { id }
}

// ---- check-in with the server ------------------------------------------------------------------

/// Ok((room name, None while waiting for approval in the panel, else whether Win+K and senders
/// without targets come here))
fn check_in(server: &str, a: &Args) -> Result<(String, Option<bool>), String> {
    let address = server.to_socket_addrs().ok().and_then(|mut a| a.next()).ok_or("Adresse unbekannt")?;
    let mut s = TcpStream::connect_timeout(&address, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
    let body = json!({"id": a.id, "name": a.name, "standby": a.standby, "default": a.default}).to_string();
    let request = format!(
        "POST /api/client HTTP/1.1\r\nHost: {server}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(request.as_bytes()).map_err(|e| e.to_string())?;
    let mut reply = String::new();
    s.read_to_string(&mut reply).map_err(|e| e.to_string())?;
    let v: Value = reply
        .split_once("\r\n\r\n")
        .and_then(|(_, b)| serde_json::from_str(b).ok())
        .ok_or("das ist kein AcerMiracast-Server (oder eine alte Version)")?;
    if v["ok"] != true {
        return Err(v["error"].as_str().unwrap_or("abgelehnt").to_string());
    }
    let room = v["room"].as_str().unwrap_or("").to_string();
    Ok((room, if v["state"] == "waiting" { None } else { Some(v["default"] == true) }))
}

// ---- picture ---------------------------------------------------------------------------------

/// One access unit with an access unit delimiter after it instead of before it: ffmpeg's H.264
/// parser hands a picture on only when it sees the start of the next one, which with a still
/// screen (one picture a second) is a second late.
fn delimited(unit: &[u8]) -> Vec<u8> {
    let body = [&[0u8, 0, 0, 1, 9][..], &[0, 0, 1, 9]].iter()
        .find(|aud| unit.starts_with(aud) && unit.len() > aud.len())
        .map_or(unit, |aud| &unit[aud.len() + 1..]);
    [body, &[0, 0, 0, 1, 9, 0xF0]].concat()
}

// ---- control channel (TCP 63630) ---------------------------------------------------------------

fn frame(text: &str) -> Vec<u8> {
    let mut f = (text.len() as u32).to_le_bytes().to_vec();
    f.extend_from_slice(text.as_bytes());
    f
}

/// What the projector sends back for one frame of the server; nothing for heartbeats, "1:100",
/// remote-control keys and the server's answers to our requests.
fn control_reply(text: &str) -> Vec<Vec<u8>> {
    let json = if let Some(plain) = text.strip_prefix("6:") {
        plain.to_string()
    } else if let Some(b64) = text.strip_prefix("7:") {
        let plain = B64.decode(b64.trim()).ok().and_then(|raw| {
            cbc::Decryptor::<Aes128>::new(SESSION_KEY.into(), &[0u8; 16].into()).decrypt_padded_vec_mut::<Pkcs7>(&raw).ok()
        });
        match plain {
            Some(p) => String::from_utf8_lossy(&p).into_owned(),
            None => return vec![],
        }
    } else {
        return vec![];
    };
    let Ok(v) = serde_json::from_str::<Value>(&json) else { return vec![] };
    let (Some(id), Some(method)) = (v["id"].as_u64(), v["method"].as_str()) else { return vec![] };
    let result = match method {
        "common.set_device_description" => json!({"capability": {"host_control": {"version": 2}}, "key": KEY_FIELD}),
        "common.request_stream" => json!({"result": "allow"}),
        _ => json!(0),
    };
    let mut out = vec![frame(&format!("JSONRPC:2:{}", json!({"jsonrpc": "2.0", "result": result, "id": id})))];
    if method == "common.set_device_description" {
        out.push(frame(&format!("JSONRPC:2:{}", json!({"jsonrpc": "2.0", "method": "common.assign_role", "params": {"role": "host"}, "id": 0}))));
    }
    out
}

fn control(mut s: TcpStream) {
    let mut len = [0u8; 4];
    while s.read_exact(&mut len).is_ok() {
        let n = u32::from_le_bytes(len) as usize;
        if n > 1 << 20 {
            return;
        }
        let mut data = vec![0u8; n];
        if s.read_exact(&mut data).is_err() {
            return;
        }
        for reply in control_reply(&String::from_utf8_lossy(&data)) {
            if s.write_all(&reply).is_err() {
                return;
            }
        }
    }
}

// ---- discovery and mirror request (UDP 2425) ---------------------------------------------------

fn udp(sock: UdpSocket, name: String) {
    let mut buf = [0u8; 2048];
    loop {
        let Ok((n, peer)) = sock.recv_from(&mut buf) else { continue };
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        // "2:<time>:User:<host>:<command>:..."
        let answer = match String::from_utf8_lossy(&buf[..n]).split(':').nth(4) {
            Some("1") => format!("2:{t}:root:{name}:3:vendor=acer:model=ezcast:service=13bd").into_bytes(),
            Some("34") => {
                let mut a = format!("1:{t}:root:{name}:34\0").into_bytes();
                for v in [1u32, 0x1001, 1280, 720, 0, 0] {
                    a.extend_from_slice(&v.to_le_bytes());
                }
                a
            }
            _ => continue,
        };
        let _ = sock.send_to(&answer, peer);
    }
}

// ---- picture (TCP 2425) ------------------------------------------------------------------------

fn player(fullscreen: bool) -> std::io::Result<Child> {
    let mut cmd = Command::new("ffplay");
    // ffplay waits for the screen's vsync before each picture; on Wayland (cage on the rack PC) a
    // late frame callback held it for seconds, and the stream piled up in front of it. The
    // compositor shows the newest picture anyway, so nothing tears without the wait.
    cmd.env("SDL_RENDER_VSYNC", "0");
    // -framerate above the real rate: every frame is shown as soon as it is decoded
    // no "-fflags nobuffer": it throws away what was read for probing, the first key frame, and the
    // window stays black until the next one
    cmd.args(["-hide_banner", "-loglevel", "error", "-flags", "low_delay", "-framedrop",
              "-probesize", "32", "-analyzeduration", "0", "-f", "h264", "-framerate", "60",
              "-window_title", "AcerMiracast"]);
    if fullscreen {
        cmd.arg("-fs");
    }
    cmd.args(["-i", "pipe:0"]).stdin(Stdio::piped()).stdout(Stdio::null()).spawn()
}

/// Pictures that may wait for ffplay (about 0.2 s at 30 per second); more and the client skips
/// ahead to a key frame instead of letting the delay grow.
const WAITING: usize = 6;

/// true when the access unit holds an IDR picture, where ffplay can pick up again.
fn is_key(unit: &[u8]) -> bool {
    unit.windows(4).any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1F == 5)
}

/// Hands the pictures to ffplay, in a thread of its own so that the network is always read.
fn feed(mut stdin: ChildStdin, pictures: Receiver<Vec<u8>>, ending: Arc<AtomicBool>) {
    for picture in pictures {
        if stdin.write_all(&picture).is_err() {
            if ending.load(Ordering::Relaxed) {
                return;
            }
            println!("Bildfenster geschlossen, Client beendet");
            exit(0);
        }
    }
}

fn picture(mut s: TcpStream, fullscreen: bool) {
    let peer = s.peer_addr().map(|p| p.ip().to_string()).unwrap_or_default();
    let mut shown: Option<(Child, SyncSender<Vec<u8>>)> = None;
    let ending = Arc::new(AtomicBool::new(false));
    let mut frames = 0u64;
    let mut missing = false;
    let mut skipping = false;
    let mut skipped = 0u64;
    let mut head = [0u8; 8];
    while s.read_exact(&mut head).is_ok() {
        let n = u32::from_le_bytes(head[4..8].try_into().unwrap()) as usize;
        if !(24..=8 << 20).contains(&n) {
            break;
        }
        let mut body = vec![0u8; n];
        if s.read_exact(&mut body).is_err() {
            break;
        }
        let word = |i: usize| u32::from_le_bytes(body[4 * i..4 * i + 4].try_into().unwrap());
        match word(0) {
            9 => println!("{peer}: Server '{}' verbunden", String::from_utf8_lossy(&body[24..])),
            6 => {
                if s.write_all(&STREAM_ALLOWED).is_err() {
                    break;
                }
            }
            2 => {
                frames += 1;
                if shown.is_none() && !missing {
                    match player(fullscreen) {
                        Ok(mut child) => {
                            let (tx, rx) = sync_channel(WAITING);
                            let (stdin, ending) = (child.stdin.take().unwrap(), ending.clone());
                            thread::spawn(move || feed(stdin, rx, ending));
                            shown = Some((child, tx));
                        }
                        Err(e) => {
                            missing = true;
                            eprintln!("ffplay lässt sich nicht starten ({e}): ffmpeg installieren (Windows: winget install Gyan.FFmpeg) \
                                       oder ffplay neben dieses Programm legen. Bilder kommen an, werden aber nicht gezeigt.");
                        }
                    }
                }
                let Some((_, tx)) = &shown else { continue };
                let unit = &body[24..];
                if skipping && !is_key(unit) {
                    continue;
                }
                match tx.try_send(delimited(unit)) {
                    Ok(()) => skipping = false,
                    Err(TrySendError::Full(_)) => {
                        // ffplay is behind: drop up to the next key frame and ask the server for one
                        // now (the same answer again makes it request a key frame from the sources)
                        skipping = true;
                        skipped += 1;
                        if skipped.is_power_of_two() {
                            println!("ffplay kommt nicht hinterher ({skipped}× zum nächsten Schlüsselbild gesprungen)");
                        }
                        if s.write_all(&STREAM_ALLOWED).is_err() {
                            break;
                        }
                    }
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
            _ => {} // 4 heartbeat, 8 volume
        }
    }
    ending.store(true, Ordering::Relaxed);
    if let Some((mut child, tx)) = shown {
        drop(tx);
        let _ = child.kill();
        let _ = child.wait();
    }
    println!("{peer}: Verbindung beendet nach {frames} Bildern");
}

fn main() {
    let a = args();
    let listen = |port: u16| {
        TcpListener::bind(("0.0.0.0", port)).unwrap_or_else(|e| {
            eprintln!("TCP-Port {port} ist nicht frei ({e}): läuft der Client schon?");
            exit(1)
        })
    };
    let (control_listener, picture_listener) = (listen(CONTROL_PORT), listen(PICTURE_PORT));
    // a small receive buffer: when ffplay falls behind the server notices at once and skips ahead,
    // instead of seconds of video piling up here
    let _ = socket2::SockRef::from(&picture_listener).set_recv_buffer_size(64 * 1024);
    let sock = UdpSocket::bind(("0.0.0.0", PICTURE_PORT)).unwrap_or_else(|e| {
        eprintln!("UDP-Port {PICTURE_PORT} ist nicht frei ({e})");
        exit(1)
    });
    let name = a.name.clone();
    thread::spawn(move || udp(sock, name));
    thread::spawn(move || {
        for conn in control_listener.incoming().flatten() {
            thread::spawn(move || control(conn));
        }
    });
    let fullscreen = a.fullscreen;
    thread::spawn(move || {
        for conn in picture_listener.incoming().flatten() {
            let _ = conn.set_nodelay(true);
            thread::spawn(move || picture(conn, fullscreen));
        }
    });
    println!("acermiracast-client '{}' (Ausgang {}): meldet sich bei {} an", a.name, a.id, a.server);
    let mut last = String::new();
    loop {
        let now = match check_in(&a.server, &a) {
            Ok((room, None)) => format!("bei „{room}“ gemeldet als Ausgang {}: wartet auf Freigabe im Panel (Verwaltung, Ziele)", a.id),
            Ok((room, Some(true))) => format!("angemeldet bei „{room}“ als Ausgang {}: zeigt auch Win+K", a.id),
            Ok((room, Some(false))) => format!("angemeldet bei „{room}“ als Ausgang {}: zeigt nur, was hierher geschickt wird", a.id),
            Err(e) => format!("Server {} nicht erreichbar: {e}", a.server),
        };
        if now != last {
            println!("{now}");
            last = now;
        }
        thread::sleep(Duration::from_secs(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_frames_are_found() {
        assert!(is_key(&[0, 0, 0, 1, 9, 0xF0, 0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65, 0x88]));
        assert!(!is_key(&[0, 0, 0, 1, 9, 0xF0, 0, 0, 1, 0x41, 0x9A, 0x65]));
    }

    #[test]
    fn answers_like_the_projector() {
        let hello = "6:{\"id\":1,\"jsonrpc\":\"2.0\",\"method\":\"common.set_device_description\",\"params\":{\"hostname\":\"Plintus\"}}\n";
        let r = control_reply(hello);
        assert_eq!(r.len(), 2);
        assert!(String::from_utf8_lossy(&r[0]).contains(KEY_FIELD));
        assert!(String::from_utf8_lossy(&r[1]).contains("common.assign_role"));
        // request_stream (id 5) as the server sent it in the capture, encrypted with the session key
        let r = control_reply("7:F3+74whCdr85SNEHnQ9yY0bF/GOO+PT9v2mb3kwRX2vVLKYrUKqQPQFWebsn9XaXqgv9hmUl2nu1SBpgWFgJRQ==");
        let text = String::from_utf8_lossy(&r[0][4..]).into_owned();
        assert!(text.starts_with("JSONRPC:2:{"));
        let v: Value = serde_json::from_str(&text[10..]).unwrap();
        assert_eq!((v["id"].as_u64(), v["result"]["result"].as_str()), (Some(5), Some("allow")));
        assert!(control_reply("{\"jsonrpc\":2.0, \"method\": \"heartbeat\"}").is_empty());
        assert!(control_reply("1:100").is_empty());
        assert_eq!(id_from("TV Wohnzimmer"), "tv-wohnzimmer");
        assert_eq!(id_from("  Rack-PC!! "), "rack-pc");
        assert_eq!(id_from("ÄÖÜ"), "client");
        assert_eq!(delimited(&[0, 0, 0, 1, 9, 0x10, 0, 0, 1, 0x65]), [0, 0, 1, 0x65, 0, 0, 0, 1, 9, 0xF0]);
    }
}
