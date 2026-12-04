//! Puts sources side by side for one output, like the projector's own split: each in its tile
//! (outputs.rs Place: halves, quarters) on black. Every input is decoded and scaled (keeping its
//! shape) by its own ffmpeg; a timer puts the newest tile of each into the picture at the output's
//! frame rate, one more ffmpeg encodes that as H.264 CBP (as the transcoder in media.rs does) and
//! the access units go to the output. Nothing waits for an input that sends no new frame (a still
//! shared screen): its last tile stays. A new layout moves the tiles without stopping the encoder,
//! and a source whose tile keeps its size keeps its decoder: no wait for a key frame then.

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

/// One source's decoder and where its tile goes.
struct Tile {
    id: u64,
    size: (usize, usize),
    slot: Arc<Mutex<Slot>>,
    tx: SyncSender<Vec<u8>>,
    child: Child,
}

struct Slot {
    x: usize,
    y: usize,
    /// the newest tile, put back after a layout change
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
    pub fn start(tiles: &[(u64, (usize, usize, usize, usize))], out: Output, width: u32, height: u32, fps: u32) -> io::Result<Compositor> {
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
            "-c:v", "libx264", "-profile:v", "baseline", "-level", "3.1", "-preset", "ultrafast", "-tune", "zerolatency",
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
        c.set_layout(tiles)?;
        Ok(c)
    }

    /// Moves the sources to new tiles. A source whose tile keeps its size keeps its decoder and
    /// its picture; the others get a new decoder (black until their next key frame).
    pub fn set_layout(&mut self, tiles: &[(u64, (usize, usize, usize, usize))]) -> io::Result<()> {
        let (w, h) = (self.width, self.height);
        let mut old = std::mem::take(&mut self.tiles);
        let mut fresh = Vec::new();
        for &(id, (_, _, tw, th)) in tiles {
            if !old.iter().any(|t| t.id == id && t.size == (tw, th)) {
                fresh.push(decoder(id, tw, th, w, h, &self.picture)?); // on error the old layout stays
            }
        }
        let mut picture = self.picture.lock().unwrap();
        black(&mut picture, w, h);
        for &(id, (x, y, tw, th)) in tiles {
            let tile = match old.iter().position(|t| t.id == id && t.size == (tw, th)) {
                Some(i) => old.swap_remove(i),
                None => fresh.remove(fresh.iter().position(|t| t.id == id).unwrap()),
            };
            {
                let mut slot = tile.slot.lock().unwrap();
                (slot.x, slot.y) = (x, y);
                if !slot.last.is_empty() {
                    paste(&mut picture, w, h, &slot.last, tw, th, x, y);
                }
            }
            self.tiles.push(tile);
        }
        for t in &old {
            t.slot.lock().unwrap().gone = true; // under the picture lock: no late frame of it lands
        }
        drop(picture);
        for mut t in old {
            let _ = t.child.kill();
            let _ = t.child.wait();
        }
        log(format!("split screen of {} sources", tiles.len()));
        Ok(())
    }

    /// One H.264 access unit of session `id`.
    pub fn feed(&self, id: u64, unit: &[u8]) {
        if let Some(t) = self.tiles.iter().find(|t| t.id == id) {
            let _ = t.tx.try_send(delimited(unit)); // a slow decoder loses frames instead of stalling the session
        }
    }
}

/// ffmpeg decoding one source and scaling it into its tile (tw x th), and the thread that puts
/// each decoded tile into the picture where the tile's slot says.
fn decoder(id: u64, tw: usize, th: usize, w: usize, h: usize, picture: &Arc<Mutex<Vec<u8>>>) -> io::Result<Tile> {
    let scale = format!("scale={tw}:{th}:force_original_aspect_ratio=decrease:force_divisible_by=2,pad={tw}:{th}:(ow-iw)/2:(oh-ih)/2");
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
    let slot = Arc::new(Mutex::new(Slot { x: 0, y: 0, last: Vec::new(), gone: false }));
    let (picture, thread_slot) = (picture.clone(), slot.clone());
    thread::spawn(move || {
        let mut tile = vec![0u8; tw * th * 3 / 2];
        while frames.read_exact(&mut tile).is_ok() {
            let mut picture = picture.lock().unwrap();
            let mut slot = thread_slot.lock().unwrap();
            if slot.gone {
                break;
            }
            paste(&mut picture, w, h, &tile, tw, th, slot.x, slot.y);
            slot.last.clone_from(&tile);
        }
    });
    Ok(Tile { id, size: (tw, th), slot, tx, child })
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
    fn delimiter_goes_after_the_picture() {
        assert_eq!(delimited(&[0, 0, 0, 1, 9, 0x10, 0, 0, 1, 0x65, 7]), [0, 0, 1, 0x65, 7, 0, 0, 0, 1, 9, 0xF0]);
        assert_eq!(delimited(&[0, 0, 1, 0x41, 7]), [0, 0, 1, 0x41, 7, 0, 0, 0, 1, 9, 0xF0]);
    }
}
