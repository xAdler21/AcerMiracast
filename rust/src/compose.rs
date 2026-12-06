//! Puts sources side by side for one output, like the projector's own split: each in its tile
//! (outputs.rs Place: full, halves, quarters) on black. Every source on the output is decoded and
//! scaled to the full picture (keeping its shape) by its own ffmpeg, also while it is not on screen;
//! a timer puts the newest picture of each shown source into its tile (shrunk for halves and
//! quarters) at the output's frame rate, one more ffmpeg encodes that as H.264 CBP (as the
//! transcoder in media.rs does) and the access units go to the output. Nothing waits for an input
//! that sends no new frame (a still shared screen): its last picture stays.
//!
//! A new layout only changes where the pictures go: the encoder and every decoder keep running, so
//! no switch waits for a key frame. Only a source new on the output starts black.

use std::io::{self, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::ezdisplay::Output;
use crate::hub::log;
use crate::ts::{AccessUnits, AudSplitter};

/// One source's decoder and where its picture goes.
struct Tile {
    id: u64,
    slot: Arc<Mutex<Slot>>,
    tx: SyncSender<Vec<u8>>,
    child: Child,
}

struct Slot {
    /// the tile (x, y, width, height); None: decoded but not on screen
    at: Option<(usize, usize, usize, usize)>,
    /// the newest picture, full size: put into the tile again after a layout change
    last: Vec<u8>,
    gone: bool,
}

pub struct Compositor {
    tiles: Vec<Tile>,
    picture: Arc<Mutex<Vec<u8>>>,
    width: usize,
    height: usize,
    encoder: Child,
    stop: Arc<AtomicBool>,
}

fn ffmpeg(args: &[&str]) -> io::Result<Child> {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
}

/// Copies one yuv420p tile (tw x th) into the yuv420p picture (width x height) at (x, y).
pub fn paste(picture: &mut [u8], width: usize, height: usize, tile: &[u8], tw: usize, th: usize, x: usize, y: usize) {
    let (y_size, c_size) = (width * height, width * height / 4);
    for row in 0..th {
        let to = (y + row) * width + x;
        picture[to..to + tw].copy_from_slice(&tile[row * tw..row * tw + tw]);
    }
    let (cw, ch, ctw) = (width / 2, th / 2, tw / 2);
    for plane in 0..2 {
        let (from_base, to_base) = (tw * th + plane * ctw * ch, y_size + plane * c_size);
        for row in 0..ch {
            let to = to_base + (y / 2 + row) * cw + x / 2;
            let from = from_base + row * ctw;
            picture[to..to + ctw].copy_from_slice(&tile[from..from + ctw]);
        }
    }
}

/// Puts a full-size yuv420p picture (width x height) into the tile (x, y, tw, th), shrunk by the
/// whole number width / tw (averaging each square of pixels).
pub fn place(picture: &mut [u8], width: usize, height: usize, full: &[u8], (x, y, tw, th): (usize, usize, usize, usize)) {
    let f = (width / tw.max(1)).max(1);
    if f == 1 {
        return paste(picture, width, height, full, tw, th, x, y);
    }
    let mut tile = vec![0u8; tw * th * 3 / 2];
    let planes = [(0, width, tw, th, 0), (width * height, width / 2, tw / 2, th / 2, tw * th),
                  (width * height * 5 / 4, width / 2, tw / 2, th / 2, tw * th * 5 / 4)];
    for (from, stride, pw, ph, to) in planes {
        for row in 0..ph {
            for col in 0..pw {
                let mut sum = 0u32;
                for dy in 0..f {
                    let line = from + (row * f + dy) * stride + col * f;
                    sum += full[line..line + f].iter().map(|&v| v as u32).sum::<u32>();
                }
                tile[to + row * pw + col] = (sum / (f * f) as u32) as u8;
            }
        }
    }
    paste(picture, width, height, &tile, tw, th, x, y);
}

/// One access unit with an access unit delimiter after it instead of before it: ffmpeg's H.264
/// parser hands a picture on only when it sees the start of the next one, which with a still
/// screen (one picture a second) is a second late.
pub fn delimited(unit: &[u8]) -> Vec<u8> {
    let body = [&[0u8, 0, 0, 1, 9][..], &[0, 0, 1, 9]].iter()
        .find(|aud| unit.starts_with(aud) && unit.len() > aud.len())
        .map_or(unit, |aud| &unit[aud.len() + 1..]);
    [body, &[0, 0, 0, 1, 9, 0xF0]].concat()
}

fn feeder(mut stdin: ChildStdin) -> SyncSender<Vec<u8>> {
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(60);
    thread::spawn(move || {
        for chunk in rx {
            if stdin.write_all(&chunk).is_err() {
                break;
            }
        }
    });
    tx
}

fn black(picture: &mut [u8], width: usize, height: usize) {
    picture[..width * height].fill(16); // Y 16, U and V 128
    picture[width * height..].fill(128);
}

impl Compositor {
    /// `tiles`: each session with its tile (x, y, width, height; even numbers); the picture goes to `out`.
    pub fn start(sources: &[u64], tiles: &[(u64, (usize, usize, usize, usize))], out: Output, width: u32, height: u32, fps: u32) -> io::Result<Compositor> {
        let (w, h) = (width as usize, height as usize);
        let mut picture = vec![0u8; w * h * 3 / 2];
        black(&mut picture, w, h);
        let picture = Arc::new(Mutex::new(picture));
        let stop = Arc::new(AtomicBool::new(false));

        let size = format!("{w}x{h}");
        let rate = fps.to_string();
        let gop = rate.clone();
        let mut encoder = ffmpeg(&[
            "-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", &size, "-framerate", &rate, "-i", "pipe:0",
            "-c:v", "libx264", "-profile:v", "baseline", "-level", crate::media::h264_level(height), "-preset", "ultrafast", "-tune", "zerolatency",
            "-g", &gop, "-bf", "0", "-b:v", "3M", "-maxrate", "4M", "-bufsize", "2M",
            "-x264-params", "aud=1:repeat-headers=1", "-f", "h264", "pipe:1",
        ])?;
        let mut encoded = encoder.stdout.take().unwrap();
        let mut raw = encoder.stdin.take().unwrap();
        thread::spawn(move || {
            let (mut split, mut units, mut buf) = (AudSplitter::default(), AccessUnits::default(), vec![0u8; 65536]);
            while let Ok(n @ 1..) = encoded.read(&mut buf) {
                split.feed(&buf[..n], &mut |au| {
                    if let Some(unit) = units.build(au) {
                        out.send_video(unit.data, unit.key);
                    }
                });
            }
        });
        let (timer_picture, timer_stop) = (picture.clone(), stop.clone());
        thread::spawn(move || {
            let period = Duration::from_secs(1) / fps.max(1);
            let mut next = Instant::now();
            while !timer_stop.load(Ordering::Relaxed) {
                let frame = timer_picture.lock().unwrap().clone();
                if raw.write_all(&frame).is_err() {
                    break;
                }
                next += period;
                thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
        let mut c = Compositor { tiles: Vec::new(), picture, width: w, height: h, encoder, stop };
        c.set_layout(sources, tiles)?;
        Ok(c)
    }

    /// `sources`: every source on the output, each keeps (or gets) its decoder; `tiles`: the ones on
    /// screen and where. Sources not in `sources` any more lose their decoder.
    pub fn set_layout(&mut self, sources: &[u64], tiles: &[(u64, (usize, usize, usize, usize))]) -> io::Result<()> {
        let (w, h) = (self.width, self.height);
        let mut fresh = Vec::new();
        for &id in sources {
            if !self.tiles.iter().any(|t| t.id == id) {
                fresh.push(decoder(id, w, h, &self.picture)?); // on error the old layout stays
            }
        }
        let (kept, gone): (Vec<Tile>, Vec<Tile>) = std::mem::take(&mut self.tiles).into_iter().partition(|t| sources.contains(&t.id));
        self.tiles = kept;
        self.tiles.extend(fresh);
        let mut picture = self.picture.lock().unwrap();
        black(&mut picture, w, h);
        for t in &self.tiles {
            let mut slot = t.slot.lock().unwrap();
            slot.at = tiles.iter().find(|(id, _)| *id == t.id).map(|(_, rect)| *rect);
            if let (Some(rect), false) = (slot.at, slot.last.is_empty()) {
                place(&mut picture, w, h, &slot.last, rect);
            }
        }
        for t in &gone {
            t.slot.lock().unwrap().gone = true; // under the picture lock: no late frame of it lands
        }
        drop(picture);
        for mut t in gone {
            let _ = t.child.kill();
            let _ = t.child.wait();
        }
        log(format!("split screen: {} on screen, {} decoded", tiles.len(), self.tiles.len()));
        Ok(())
    }

    /// One H.264 access unit of session `id`.
    pub fn feed(&self, id: u64, unit: &[u8]) {
        if let Some(t) = self.tiles.iter().find(|t| t.id == id) {
            let _ = t.tx.try_send(delimited(unit)); // a slow decoder loses frames instead of stalling the session
        }
    }
}

/// ffmpeg decoding one source and scaling it to the full picture (w x h, keeping its shape), and
/// the thread that keeps its newest picture and puts it into its tile.
fn decoder(id: u64, w: usize, h: usize, picture: &Arc<Mutex<Vec<u8>>>) -> io::Result<Tile> {
    let scale = format!("scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=4,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2");
    let mut child = ffmpeg(&[
        // no probing: by default ffmpeg reads seconds of video before the first tile comes out.
        // No "-fflags nobuffer": it throws away what was read for probing, which is the first
        // key frame, and the tile stays black until the next one (up to 30 s from a still screen).
        "-flags", "low_delay", "-threads", "1", "-probesize", "32", "-analyzeduration", "0",
        "-f", "h264", "-i", "pipe:0",
        "-vf", &scale, "-pix_fmt", "yuv420p", "-f", "rawvideo", "pipe:1",
    ])?;
    let mut frames = child.stdout.take().unwrap();
    let tx = feeder(child.stdin.take().unwrap());
    let slot = Arc::new(Mutex::new(Slot { at: None, last: Vec::new(), gone: false }));
    let (picture, thread_slot) = (picture.clone(), slot.clone());
    thread::spawn(move || {
        let mut frame = vec![0u8; w * h * 3 / 2];
        while frames.read_exact(&mut frame).is_ok() {
            let mut picture = picture.lock().unwrap();
            let mut slot = thread_slot.lock().unwrap();
            if slot.gone {
                break;
            }
            if let Some(rect) = slot.at {
                place(&mut picture, w, h, &frame, rect);
            }
            slot.last.clone_from(&frame);
        }
    });
    Ok(Tile { id, slot, tx, child })
}

impl Drop for Compositor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.encoder.kill();
        let _ = self.encoder.wait();
        for t in &mut self.tiles {
            let _ = t.child.kill();
            let _ = t.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_land_in_their_place() {
        let (w, h) = (8, 4);
        let mut picture = vec![0u8; w * h * 3 / 2];
        let tile: Vec<u8> = (1..=12).collect(); // 4x2: 8 Y, 2 U, 2 V
        paste(&mut picture, w, h, &tile, 4, 2, 4, 2);
        assert_eq!(&picture[2 * 8 + 4..2 * 8 + 8], &[1, 2, 3, 4]);
        assert_eq!(&picture[3 * 8 + 4..3 * 8 + 8], &[5, 6, 7, 8]);
        assert_eq!(picture[32 + 4 + 2], 9); // U row 1, column 2
        assert_eq!(picture[32 + 8 + 4 + 2], 11); // V row 1, column 2
    }

    #[test]
    fn halves_and_quarters_are_shrunk() {
        let (w, h) = (8, 4);
        let mut full = vec![0u8; w * h * 3 / 2];
        full[0] = 10; full[1] = 20; full[8] = 30; full[9] = 40; // top left 2x2 of Y: average 25
        full[32..40].fill(100); // U
        full[40..48].fill(200); // V
        let mut picture = vec![0u8; w * h * 3 / 2];
        place(&mut picture, w, h, &full, (4, 2, 4, 2));
        assert_eq!(picture[2 * 8 + 4], 25);
        assert_eq!(picture[32 + 4 + 2], 100); // U row 1, column 2
        assert_eq!(picture[40 + 4 + 2], 200); // V row 1, column 2
        let mut whole = vec![0u8; w * h * 3 / 2];
        place(&mut whole, w, h, &full, (0, 0, w, h));
        assert_eq!(whole, full);
    }

    #[test]
    fn delimiter_goes_after_the_picture() {
        assert_eq!(delimited(&[0, 0, 0, 1, 9, 0x10, 0, 0, 1, 0x65, 7]), [0, 0, 1, 0x65, 7, 0, 0, 0, 1, 9, 0xF0]);
        assert_eq!(delimited(&[0, 0, 1, 0x41, 7]), [0, 0, 1, 0x41, 7, 0, 0, 0, 1, 9, 0xF0]);
    }
}
