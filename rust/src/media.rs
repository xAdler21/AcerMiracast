//! Turns the received MPEG-TS into what the outputs need:
//!   - H.264 access units for the projector, either passed straight through (the source was
//!     asked for exactly the format the projector takes) or re-encoded by ffmpeg
//!   - JPEG preview frames for the web panel (ffmpeg, low frame rate)
//! Writes to ffmpeg go through bounded queues, so a slow ffmpeg never stalls the receiver.

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use crate::outputs::Outputs;
use crate::hub::{Hub, log};
use crate::audio::wfd_lpcm;
use crate::ts::{AccessUnits, AudSplitter, Es, TsDemux, clamp_sps_level};

#[derive(Clone, Copy)]
pub struct VideoSize {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

/// H.264 level for x264: 3.1 holds 1280x720p30, a bigger picture (1080p30) needs 4.0.
pub fn h264_level(height: u32) -> &'static str {
    if height > 720 { "4" } else { "3.1" }
}

/// The same level as level_idc in an SPS (31 = 3.1, 40 = 4.0).
fn h264_level_idc(height: u32) -> u8 {
    if height > 720 { 40 } else { 31 }
}

/// Queue in front of a child's stdin; drops data instead of blocking when the child is slow.
struct Feeder {
    tx: Option<SyncSender<Vec<u8>>>,
}

impl Feeder {
    fn new(mut stdin: ChildStdin) -> Feeder {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(512);
        thread::spawn(move || {
            for chunk in rx {
                if stdin.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
        Feeder { tx: Some(tx) }
    }

    fn feed(&self, data: &[u8]) {
        if let Some(tx) = &self.tx {
            if let Err(TrySendError::Full(_)) = tx.try_send(data.to_vec()) {
                // dropped; the decoder resynchronises
            }
        }
    }
}

/// ffmpeg reading from stdin: MPEG-TS (Win+K) or raw H.264 access units (screen sharing).
/// No "-fflags nobuffer": it throws away what was read for probing, the first key frame.
fn ffmpeg_input(raw_h264: bool) -> Vec<String> {
    let format: &[&str] = if raw_h264 { &["-f", "h264", "-framerate", "30"] } else { &["-f", "mpegts"] };
    ["-hide_banner", "-loglevel", "error", "-nostdin", "-flags", "low_delay",
     "-probesize", "200000", "-analyzeduration", "500000"]
        .iter()
        .chain(format)
        .chain(&["-i", "pipe:0", "-an"])
        .map(|s| s.to_string())
        .collect()
}

fn spawn(args: Vec<String>) -> Option<Child> {
    match Command::new("ffmpeg").args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn() {
        Ok(c) => Some(c),
        Err(e) => {
            log(format!("ffmpeg could not be started: {e}"));
            None
        }
    }
}

pub struct Pipeline {
    /// the session (hub.rs) this picture belongs to
    id: u64,
    hub: Arc<Hub>,
    demux: TsDemux,
    units: AccessUnits,
    output: Option<Outputs>,
    passthrough: bool,
    preview: Option<(Child, Feeder)>,
    transcoder: Option<(Child, Feeder)>,
    pub frames: Arc<AtomicU64>,
    audio_seen: bool,
    /// highest level_idc passed on from browser encoders (feed_h264)
    level_idc: u8,
}

impl Pipeline {
    /// Win+K: MPEG-TS in.
    pub fn new(id: u64, hub: Arc<Hub>, output: Option<Outputs>, passthrough: bool, size: &VideoSize, preview: Option<(u32, u32)>) -> Pipeline {
        Self::build(id, hub, output, passthrough, size, preview, false)
    }

    /// Screen sharing from the panel: H.264 access units in, already in the projector's format.
    pub fn new_h264(id: u64, hub: Arc<Hub>, output: Option<Outputs>, size: &VideoSize, preview: Option<(u32, u32)>) -> Pipeline {
        Self::build(id, hub, output, true, size, preview, true)
    }

    fn build(id: u64, hub: Arc<Hub>, output: Option<Outputs>, passthrough: bool, size: &VideoSize, preview: Option<(u32, u32)>,
             raw_h264: bool) -> Pipeline {
        let frames = Arc::new(AtomicU64::new(0));
        let mut p = Pipeline {
            id,
            hub: hub.clone(),
            demux: TsDemux::default(),
            units: AccessUnits::default(),
            output: output.clone(),
            passthrough,
            preview: None,
            transcoder: None,
            frames: frames.clone(),
            audio_seen: false,
            level_idc: h264_level_idc(size.height),
        };
        if let Some((fps, width)) = preview {
            let mut args = ffmpeg_input(raw_h264);
            args.extend(
                ["-vf", &format!("fps={fps},scale={width}:-2,format=yuvj420p"), "-q:v", "6", "-f", "mjpeg", "pipe:1"]
                    .iter()
                    .map(|s| s.to_string()),
            );
            if let Some(mut child) = spawn(args) {
                let stdout = child.stdout.take().unwrap();
                let feeder = Feeder::new(child.stdin.take().unwrap());
                let hub = hub.clone();
                thread::spawn(move || read_jpegs(stdout, hub, id));
                p.preview = Some((child, feeder));
            }
        }
        if let (Some(out), false) = (output, passthrough) {
            let mut args = ffmpeg_input(raw_h264);
            let (w, h, fps) = (size.width, size.height, size.fps);
            args.extend(
                [
                    "-vf",
                    &format!("fps={fps},scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,format=yuv420p"),
                    "-c:v", "libx264", "-profile:v", "baseline", "-level", h264_level(h), "-preset", "ultrafast",
                    "-tune", "zerolatency", "-g", &fps.to_string(), "-bf", "0", "-b:v", "3M", "-maxrate", "4M",
                    "-bufsize", "2M", "-x264-params", "aud=1:repeat-headers=1", "-f", "h264", "pipe:1",
                ]
                .iter()
                .map(|s| s.to_string()),
            );
            if let Some(mut child) = spawn(args) {
                let mut stdout = child.stdout.take().unwrap();
                let feeder = Feeder::new(child.stdin.take().unwrap());
                thread::spawn(move || {
                    let mut split = AudSplitter::default();
                    let mut units = AccessUnits::default();
                    let mut buf = vec![0u8; 65536];
                    while let Ok(n) = stdout.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        split.feed(&buf[..n], &mut |au| {
                            if let Some(unit) = units.build(au) {
                                out.send_video(id, unit.data, unit.key);
                            }
                        });
                    }
                });
                p.transcoder = Some((child, feeder));
            }
        }
        p
    }

    /// One RTP payload (whole TS packets).
    pub fn feed(&mut self, ts: &[u8]) {
        if let Some((_, f)) = &self.preview {
            f.feed(ts);
        }
        if let Some((_, f)) = &self.transcoder {
            f.feed(ts);
        }
        let (units, frames, output, passthrough, id) = (&mut self.units, &self.frames, &self.output, self.passthrough, self.id);
        let (hub, audio_seen) = (&self.hub, &mut self.audio_seen);
        self.demux.feed(ts, &mut |es| match es {
            Es::Video(es) => {
                frames.fetch_add(1, Ordering::Relaxed);
                if passthrough {
                    if let (Some(out), Some(unit)) = (output, units.build(es)) {
                        out.send_video(id, unit.data, unit.key);
                    }
                }
            }
            Es::Audio { data, pts_us } => {
                if !*audio_seen {
                    // the LPCM header differs between sources: log it once to check the parsing
                    *audio_seen = true;
                    let head: Vec<String> = data.iter().take(8).map(|b| format!("{b:02x}")).collect();
                    log(format!("Win+K audio: LPCM packets of {} bytes, first bytes {}", data.len(), head.join(" ")));
                }
                if let Some((_, samples)) = wfd_lpcm(data) {
                    hub.audio.push("Win+K", pts_us, 48000, 2, &samples);
                }
            }
        });
    }

    /// One H.264 access unit (Annex B) from the browser.
    pub fn feed_h264(&mut self, au: &mut [u8]) {
        clamp_sps_level(au, self.level_idc);
        if let Some((_, f)) = &self.preview {
            f.feed(au);
        }
        self.frames.fetch_add(1, Ordering::Relaxed);
        if let (Some(out), Some(unit)) = (&self.output, self.units.build(au)) {
            out.send_video(self.id, unit.data, unit.key);
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        for slot in [&mut self.preview, &mut self.transcoder] {
            if let Some((mut child, mut feeder)) = slot.take() {
                feeder.tx = None; // closes stdin
                thread::sleep(std::time::Duration::from_millis(100));
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn read_jpegs(mut stdout: impl Read, hub: Arc<Hub>, id: u64) {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 65536];
    while let Ok(n) = stdout.read(&mut chunk) {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        loop {
            let Some(start) = buf.windows(2).position(|w| w == [0xff, 0xd8]) else {
                buf.clear();
                break;
            };
            let Some(end) = buf[start + 2..].windows(2).position(|w| w == [0xff, 0xd9]) else {
                buf.drain(..start);
                break;
            };
            let end = start + 2 + end + 2;
            hub.publish(id, buf[start..end].to_vec());
            buf.drain(..end);
        }
    }
}
