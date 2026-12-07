use anyhow::{Context, Result};
use arboard::{Clipboard, ImageData};
use protocol::session::ClipboardData;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;

pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Larger text is not synced: a single control message that size holds up input for seconds on
/// a small relay, and anything over the 16 MiB Noise frame limit would end the session.
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 8 * 1024 * 1024;
/// Cap for the one-off push of text already on the clipboard when a session starts.
pub const MAX_INITIAL_TEXT_BYTES: usize = 256 * 1024;

const CLIPBOARD_RETRY_BACKOFFS: &[Duration] = &[
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(500),
];
const CLIPBOARD_RETRY_WINDOW: Duration = Duration::from_secs(60);

enum WriteLocalError {
    Transient(anyhow::Error),
    Permanent(anyhow::Error),
}

#[derive(Default)]
struct ApplierQueue {
    pending: Option<(u64, ClipboardData)>,
    next_gen: u64,
    closed: bool,
}

/// Single-thread latest-wins remote clipboard applier that survives UAC desktop lockouts.
pub struct ClipboardApplier {
    queue: Arc<(Mutex<ApplierQueue>, Condvar)>,
    #[cfg(test)]
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ClipboardApplier {
    pub fn enqueue(&self, data: ClipboardData) {
        let (lock, cvar) = &*self.queue;
        let mut q = lock.lock().unwrap();
        q.next_gen = q.next_gen.wrapping_add(1);
        let gen = q.next_gen;
        q.pending = Some((gen, data));
        cvar.notify_one();
    }

    #[cfg(test)]
    fn join(mut self) {
        {
            let (lock, cvar) = &*self.queue;
            let mut q = lock.lock().unwrap();
            q.closed = true;
            cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ClipboardApplier {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        let mut q = lock.lock().unwrap();
        q.closed = true;
        cvar.notify_all();
    }
}

#[derive(Clone)]
pub struct ClipboardSync {
    last_hash: Arc<Mutex<[u8; 32]>>,
    last_seq: Arc<AtomicU32>,
    pub enabled: Arc<AtomicBool>,
}

impl Default for ClipboardSync {
    fn default() -> Self {
        Self::new(true)
    }
}

impl ClipboardSync {
    pub fn new(enabled: bool) -> Self {
        Self::with_enabled_flag(Arc::new(AtomicBool::new(enabled)))
    }

    pub fn with_enabled_flag(enabled: Arc<AtomicBool>) -> Self {
        let seq = unsafe { GetClipboardSequenceNumber() };
        Self {
            last_hash: Arc::new(Mutex::new([0u8; 32])),
            last_seq: Arc::new(AtomicU32::new(seq)),
            enabled,
        }
    }

    /// Computes a deterministic SHA-256 hash for deduping text/image clipboard updates.
    pub fn hash_data(data: &ClipboardData) -> [u8; 32] {
        let mut h = Sha256::new();
        match data {
            ClipboardData::Text(t) => {
                h.update([0x01]);
                h.update(t.as_bytes());
            }
            ClipboardData::ImagePng(bytes) => {
                h.update([0x02]);
                h.update(bytes);
            }
        }
        h.finalize().into()
    }

    /// Checks whether `data` differs from the most recent applied/observed clipboard hash,
    /// and if so records it as the latest hash.
    pub fn record_if_new(&self, data: &ClipboardData) -> bool {
        let hash = Self::hash_data(data);
        let mut guard = self.last_hash.lock().unwrap();
        if *guard == hash {
            false
        } else {
            *guard = hash;
            true
        }
    }

    /// Short `(kind, bytes)` description for logs (never the content).
    pub fn describe(data: &ClipboardData) -> (&'static str, usize) {
        match data {
            ClipboardData::Text(t) => ("text", t.len()),
            ClipboardData::ImagePng(b) => ("image", b.len()),
        }
    }

    /// Local text worth sending to the peer: non-empty, at most `limit` bytes, and different from
    /// what was last sent or applied (then recorded as the latest hash).
    pub fn local_text_update(&self, text: String, limit: usize) -> Option<ClipboardData> {
        if text.is_empty() {
            return None;
        }
        if text.len() > limit {
            tracing::warn!(
                "clipboard text too large to sync ({} bytes > {limit})",
                text.len()
            );
            return None;
        }
        let data = ClipboardData::Text(text);
        self.record_if_new(&data).then_some(data)
    }

    fn local_image_update(&self, img: &ImageData) -> Option<ClipboardData> {
        let png = encode_rgba_to_png(img.width as u32, img.height as u32, img.bytes.as_ref()).ok()?;
        if png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
            tracing::warn!(
                "clipboard image too large ({} bytes > 8 MiB), skipping sync",
                png.len()
            );
            return None;
        }
        let data = ClipboardData::ImagePng(png);
        self.record_if_new(&data).then_some(data)
    }

    pub fn spawn_applier(&self, stop: Arc<AtomicBool>) -> ClipboardApplier {
        self.spawn_applier_with(
            stop,
            CLIPBOARD_RETRY_BACKOFFS,
            CLIPBOARD_RETRY_WINDOW,
            Self::write_local_classified,
            || unsafe { GetClipboardSequenceNumber() },
        )
    }

    fn spawn_applier_with<W, S>(
        &self,
        stop: Arc<AtomicBool>,
        backoffs: &'static [Duration],
        retry_window: Duration,
        write_fn: W,
        on_applied_seq: S,
    ) -> ClipboardApplier
    where
        W: FnMut(&ClipboardData) -> std::result::Result<(), WriteLocalError> + Send + 'static,
        S: FnMut() -> u32 + Send + 'static,
    {
        let queue = Arc::new((Mutex::new(ApplierQueue::default()), Condvar::new()));
        let sync = self.clone();
        let q_worker = Arc::clone(&queue);
        let handle = std::thread::Builder::new()
            .name("flashdesk-clipboard-apply".into())
            .spawn(move || {
                run_applier_loop(
                    sync,
                    q_worker,
                    stop,
                    backoffs,
                    retry_window,
                    write_fn,
                    on_applied_seq,
                );
            })
            .ok();
        #[cfg(not(test))]
        let _ = handle;
        ClipboardApplier {
            queue,
            #[cfg(test)]
            handle,
        }
    }

    fn write_local_classified(data: &ClipboardData) -> std::result::Result<(), WriteLocalError> {
        match data {
            ClipboardData::Text(text) => {
                let mut cb = Clipboard::new()
                    .context("failed to open Windows clipboard")
                    .map_err(WriteLocalError::Transient)?;
                cb.set_text(text.clone())
                    .context("failed to set clipboard text")
                    .map_err(WriteLocalError::Transient)?;
            }
            ClipboardData::ImagePng(png_bytes) => {
                if png_bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                    return Err(WriteLocalError::Permanent(anyhow::anyhow!(
                        "remote clipboard image exceeds 8 MiB limit"
                    )));
                }
                let (w, h, rgba) =
                    decode_png_to_rgba(png_bytes).map_err(WriteLocalError::Permanent)?;
                let mut cb = Clipboard::new()
                    .context("failed to open Windows clipboard")
                    .map_err(WriteLocalError::Transient)?;
                cb.set_image(ImageData {
                    width: w as usize,
                    height: h as usize,
                    bytes: Cow::Owned(rgba),
                })
                .context("failed to set clipboard image")
                .map_err(WriteLocalError::Transient)?;
            }
        }
        Ok(())
    }

    /// Spawns a background clipboard watcher thread that fires `on_local_change`
    /// whenever local text or image content changes.
    ///
    /// With `push_initial_text`, text already on the clipboard when the session starts is sent
    /// once right away, so "copy here, connect, paste there" works (the viewer side uses this;
    /// both sides doing it would swap the two clipboards). Images are left to the next change:
    /// a multi-megabyte PNG would hold up input on a small relay right after connecting.
    pub fn spawn_watcher<F>(&self, stop: Arc<AtomicBool>, push_initial_text: bool, on_local_change: F)
    where
        F: Fn(ClipboardData) + Send + 'static,
    {
        let sync = self.clone();
        let notify = move |data: ClipboardData| {
            let (kind, bytes) = Self::describe(&data);
            tracing::info!("clipboard: sending local {kind} to peer ({bytes} bytes)");
            on_local_change(data);
        };
        let _ = std::thread::Builder::new()
            .name("flashdesk-clipboard".into())
            .spawn(move || {
                if push_initial_text && sync.enabled.load(Ordering::Relaxed) {
                    if let Ok(text) = Clipboard::new().and_then(|mut cb| cb.get_text()) {
                        if let Some(data) = sync.local_text_update(text, MAX_INITIAL_TEXT_BYTES) {
                            notify(data);
                        }
                    }
                }
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(250));
                    if !sync.enabled.load(Ordering::Relaxed) {
                        continue;
                    }
                    let seq = unsafe { GetClipboardSequenceNumber() };
                    let prev = sync.last_seq.load(Ordering::Relaxed);
                    if seq == 0 || seq == prev {
                        continue;
                    }

                    // `continue` before recording `seq` = read again next tick (clipboard held
                    // by another program); the change is not lost.
                    let Ok(mut cb) = Clipboard::new() else {
                        continue;
                    };
                    let update = match cb.get_text() {
                        Ok(text) if !text.is_empty() => {
                            sync.local_text_update(text, MAX_CLIPBOARD_TEXT_BYTES)
                        }
                        Err(arboard::Error::ClipboardOccupied) => continue,
                        _ => match cb.get_image() {
                            Ok(img) => sync.local_image_update(&img),
                            Err(arboard::Error::ClipboardOccupied) => continue,
                            Err(_) => None,
                        },
                    };
                    sync.last_seq.store(seq, Ordering::Relaxed);
                    if let Some(data) = update {
                        notify(data);
                    }
                }
            });
    }
}

fn run_applier_loop<W, S>(
    sync: ClipboardSync,
    queue: Arc<(Mutex<ApplierQueue>, Condvar)>,
    stop: Arc<AtomicBool>,
    backoffs: &[Duration],
    retry_window: Duration,
    mut write_fn: W,
    mut on_applied_seq: S,
) where
    W: FnMut(&ClipboardData) -> std::result::Result<(), WriteLocalError>,
    S: FnMut() -> u32,
{
    loop {
        let (cur_gen, data) = {
            let (lock, cvar) = &*queue;
            let mut q = lock.lock().unwrap();
            loop {
                if stop.load(Ordering::Relaxed) || q.closed {
                    return;
                }
                if let Some(item) = q.pending.take() {
                    break item;
                }
                let (guard, _) = cvar.wait_timeout(q, Duration::from_millis(250)).unwrap();
                q = guard;
            }
        };

        if !sync.enabled.load(Ordering::Relaxed) {
            continue;
        }
        let hash = ClipboardSync::hash_data(&data);
        if *sync.last_hash.lock().unwrap() == hash {
            continue;
        }

        let started = Instant::now();
        let mut attempt = 0usize;
        let mut logged_retry = false;
        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if !sync.enabled.load(Ordering::Relaxed) {
                break;
            }
            {
                let (lock, _) = &*queue;
                let q = lock.lock().unwrap();
                if q.closed {
                    return;
                }
                if q.pending.as_ref().is_some_and(|(g, _)| *g != cur_gen) {
                    break;
                }
            }

            let prev_hash = {
                let mut guard = sync.last_hash.lock().unwrap();
                if *guard == hash {
                    break;
                }
                std::mem::replace(&mut *guard, hash)
            };

            match write_fn(&data) {
                Ok(()) => {
                    let seq = on_applied_seq();
                    sync.last_seq.store(seq, Ordering::Relaxed);
                    let (kind, bytes) = ClipboardSync::describe(&data);
                    tracing::info!("clipboard: applied {kind} from peer ({bytes} bytes)");
                    break;
                }
                Err(WriteLocalError::Permanent(e)) => {
                    let mut guard = sync.last_hash.lock().unwrap();
                    if *guard == hash {
                        *guard = prev_hash;
                    }
                    tracing::warn!("clipboard: permanent apply error: {e:#}");
                    break;
                }
                Err(WriteLocalError::Transient(e)) => {
                    let mut guard = sync.last_hash.lock().unwrap();
                    if *guard == hash {
                        *guard = prev_hash;
                    }
                    if started.elapsed() >= retry_window {
                        tracing::warn!(
                            "clipboard: dropped remote update after {:?} retries: {e:#}",
                            retry_window
                        );
                        break;
                    }
                    if !logged_retry {
                        logged_retry = true;
                        tracing::info!(
                            "clipboard: local clipboard busy/locked (e.g. UAC), retrying: {e:#}"
                        );
                    }
                    let delay = backoffs
                        .get(attempt)
                        .or_else(|| backoffs.last())
                        .copied()
                        .unwrap_or(Duration::from_millis(100));
                    attempt += 1;

                    let (lock, cvar) = &*queue;
                    let mut q = lock.lock().unwrap();
                    let deadline = Instant::now() + delay;
                    loop {
                        if stop.load(Ordering::Relaxed) || q.closed {
                            return;
                        }
                        if q.pending.as_ref().is_some_and(|(g, _)| *g != cur_gen) {
                            break;
                        }
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        let (guard, timeout_res) = cvar
                            .wait_timeout(q, deadline.saturating_duration_since(now))
                            .unwrap();
                        q = guard;
                        if timeout_res.timed_out() {
                            break;
                        }
                    }
                    if q.pending.as_ref().is_some_and(|(g, _)| *g != cur_gen) {
                        break;
                    }
                }
            }
        }
    }
}

pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    anyhow::ensure!(width > 0 && height > 0, "invalid image dimensions");
    anyhow::ensure!(
        rgba.len() == (width as usize) * (height as usize) * 4,
        "RGBA buffer size mismatch"
    );
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().context("PNG write_header failed")?;
        writer
            .write_image_data(rgba)
            .context("PNG write_image_data failed")?;
    }
    Ok(out)
}

pub fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().context("PNG read_info failed")?;
    let buf_size = reader
        .output_buffer_size()
        .context("PNG decoder reported empty output buffer")?;
    let mut buf = vec![0u8; buf_size];
    let info = reader
        .next_frame(&mut buf)
        .context("PNG next_frame failed")?;
    buf.truncate(info.buffer_size());

    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for rgb in buf.chunks_exact(3) {
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for ga in buf.chunks_exact(2) {
                out.extend_from_slice(&[ga[0], ga[0], ga[0], ga[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for &g in &buf {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        other => anyhow::bail!("unsupported PNG color type: {other:?}"),
    };

    Ok((info.width, info.height, rgba))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_rgba_encode_decode_roundtrip() {
        let (w, h) = (8u32, 6u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x * 30) as u8, (y * 40) as u8, 180, 255]);
            }
        }
        let png = encode_rgba_to_png(w, h, &rgba).unwrap();
        let (dw, dh, drgba) = decode_png_to_rgba(&png).unwrap();
        assert_eq!((dw, dh), (w, h));
        assert_eq!(drgba, rgba);
    }

    #[test]
    fn text_updates_respect_size_limit_and_dedup() {
        let sync = ClipboardSync::new(true);
        assert!(sync.local_text_update(String::new(), 10).is_none(), "empty");
        assert!(sync.local_text_update("x".repeat(11), 10).is_none(), "over the limit");
        assert!(sync.local_text_update("x".repeat(10), 10).is_some(), "at the limit");
        assert!(sync.local_text_update("x".repeat(10), 10).is_none(), "duplicate");
        // A rejected text is not recorded: the same text still goes out under a larger limit.
        assert!(sync.local_text_update("y".repeat(20), 10).is_none());
        assert!(sync.local_text_update("y".repeat(20), 100).is_some());
    }

    #[test]
    fn text_limits_stay_well_below_the_frame_limit() {
        assert!(MAX_INITIAL_TEXT_BYTES < MAX_CLIPBOARD_TEXT_BYTES);
        // bincode adds a few bytes of enum tags and length prefixes around the text.
        assert!(MAX_CLIPBOARD_TEXT_BYTES + 1024 < protocol::framing::MAX_FRAME_LEN);
    }

    #[test]
    fn clipboard_dedup_prevents_echo() {
        let sync = ClipboardSync::new(true);
        let msg = ClipboardData::Text("hello FlashDesk 剪切板".into());
        assert!(sync.record_if_new(&msg));
        assert!(!sync.record_if_new(&msg));
        let msg2 = ClipboardData::Text("changed".into());
        assert!(sync.record_if_new(&msg2));
    }

    #[test]
    fn applier_retries_transient_uac_failure_until_success() {
        let sync = ClipboardSync::new(true);
        let stop = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_w = Arc::clone(&calls);
        let attempt = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempt_w = Arc::clone(&attempt);
        let applied_done = Arc::new((Mutex::new(false), Condvar::new()));
        let applied_w = Arc::clone(&applied_done);
        static TEST_BACKOFFS: &[Duration] = &[Duration::from_millis(15)];

        let applier = sync.spawn_applier_with(
            Arc::clone(&stop),
            TEST_BACKOFFS,
            Duration::from_secs(5),
            move |data| {
                let n = attempt_w.fetch_add(1, Ordering::SeqCst) + 1;
                if let ClipboardData::Text(t) = data {
                    calls_w.lock().unwrap().push(t.clone());
                }
                if n <= 5 {
                    Err(WriteLocalError::Transient(anyhow::anyhow!(
                        "UAC secure desktop active"
                    )))
                } else {
                    let (lk, cv) = &*applied_w;
                    *lk.lock().unwrap() = true;
                    cv.notify_all();
                    Ok(())
                }
            },
            || 77,
        );

        applier.enqueue(ClipboardData::Text("uac-secret-paste".into()));
        let (lk, cv) = &*applied_done;
        let mut done = lk.lock().unwrap();
        while !*done {
            let (g, res) = cv.wait_timeout(done, Duration::from_secs(2)).unwrap();
            done = g;
            assert!(!res.timed_out(), "timed out waiting for retry recovery");
        }
        drop(done);

        assert_eq!(attempt.load(Ordering::SeqCst), 6);
        assert_eq!(calls.lock().unwrap().len(), 6);
        applier.join();
    }

    #[test]
    fn applier_latest_wins_no_stale_overwrite() {
        let sync = ClipboardSync::new(true);
        let stop = Arc::new(AtomicBool::new(false));
        let written = Arc::new(Mutex::new(Vec::<String>::new()));
        let written_w = Arc::clone(&written);
        let a_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let a_entered_w = Arc::clone(&a_entered);
        let release_a = Arc::new((Mutex::new(false), Condvar::new()));
        let release_a_w = Arc::clone(&release_a);
        let b_done = Arc::new((Mutex::new(false), Condvar::new()));
        let b_done_w = Arc::clone(&b_done);
        static TEST_BACKOFFS: &[Duration] = &[Duration::from_millis(50)];

        let applier = sync.spawn_applier_with(
            Arc::clone(&stop),
            TEST_BACKOFFS,
            Duration::from_secs(5),
            move |data| match data {
                ClipboardData::Text(t) if t == "A" => {
                    {
                        let (lk, cv) = &*a_entered_w;
                        *lk.lock().unwrap() = true;
                        cv.notify_all();
                    }
                    {
                        let (lk, cv) = &*release_a_w;
                        let mut g = lk.lock().unwrap();
                        while !*g {
                            g = cv.wait(g).unwrap();
                        }
                    }
                    Err(WriteLocalError::Transient(anyhow::anyhow!("A blocked")))
                }
                ClipboardData::Text(t) => {
                    written_w.lock().unwrap().push(t.clone());
                    let (lk, cv) = &*b_done_w;
                    *lk.lock().unwrap() = true;
                    cv.notify_all();
                    Ok(())
                }
                _ => Ok(()),
            },
            || 1,
        );

        applier.enqueue(ClipboardData::Text("A".into()));
        {
            let (lk, cv) = &*a_entered;
            let mut g = lk.lock().unwrap();
            while !*g {
                let (ng, res) = cv.wait_timeout(g, Duration::from_secs(2)).unwrap();
                g = ng;
                assert!(!res.timed_out());
            }
        }
        // Enqueue B while A is failing, then unblock A so A returns Transient.
        applier.enqueue(ClipboardData::Text("B".into()));
        {
            let (lk, cv) = &*release_a;
            *lk.lock().unwrap() = true;
            cv.notify_all();
        }
        {
            let (lk, cv) = &*b_done;
            let mut g = lk.lock().unwrap();
            while !*g {
                let (ng, res) = cv.wait_timeout(g, Duration::from_secs(2)).unwrap();
                g = ng;
                assert!(!res.timed_out());
            }
        }

        assert_eq!(*written.lock().unwrap(), vec!["B".to_string()]);
        applier.join();
    }

    #[test]
    fn applier_does_not_retry_permanent_error() {
        let sync = ClipboardSync::new(true);
        let stop = Arc::new(AtomicBool::new(false));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_w = Arc::clone(&attempts);
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_w = Arc::clone(&done);
        static TEST_BACKOFFS: &[Duration] = &[Duration::from_millis(10)];

        let applier = sync.spawn_applier_with(
            Arc::clone(&stop),
            TEST_BACKOFFS,
            Duration::from_secs(5),
            move |_| {
                attempts_w.fetch_add(1, Ordering::SeqCst);
                let (lk, cv) = &*done_w;
                *lk.lock().unwrap() = true;
                cv.notify_all();
                Err(WriteLocalError::Permanent(anyhow::anyhow!("corrupt PNG")))
            },
            || 1,
        );

        applier.enqueue(ClipboardData::ImagePng(vec![1, 2, 3]));
        let (lk, cv) = &*done;
        let mut g = lk.lock().unwrap();
        while !*g {
            let (ng, res) = cv.wait_timeout(g, Duration::from_secs(2)).unwrap();
            g = ng;
            assert!(!res.timed_out());
        }
        drop(g);
        // Wait briefly to confirm no second attempt is scheduled.
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        applier.join();
    }

    #[test]
    fn applier_exits_promptly_on_stop_or_drop() {
        let sync = ClipboardSync::new(true);
        let stop = Arc::new(AtomicBool::new(false));
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let started_w = Arc::clone(&started);
        static LONG_BACKOFFS: &[Duration] = &[Duration::from_secs(10)];

        let mut applier = sync.spawn_applier_with(
            Arc::clone(&stop),
            LONG_BACKOFFS,
            Duration::from_secs(60),
            move |_| {
                let (lk, cv) = &*started_w;
                *lk.lock().unwrap() = true;
                cv.notify_all();
                Err(WriteLocalError::Transient(anyhow::anyhow!("busy")))
            },
            || 1,
        );

        applier.enqueue(ClipboardData::Text("waiting".into()));
        {
            let (lk, cv) = &*started;
            let mut g = lk.lock().unwrap();
            while !*g {
                let (ng, res) = cv.wait_timeout(g, Duration::from_secs(2)).unwrap();
                g = ng;
                assert!(!res.timed_out());
            }
        }
        let handle = applier.handle.take().unwrap();
        let t0 = Instant::now();
        drop(applier);
        handle.join().expect("worker panicked");
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "applier worker took {:?} to exit after drop",
            t0.elapsed()
        );
    }
}
