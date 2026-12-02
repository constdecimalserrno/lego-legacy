//! The headless host: no window, no device, uncapped.
//!
//! What it presents and mixes is recorded rather than shown, which is what
//! makes it the host every test runs on. Input comes from a route, so a
//! headless run is a function of that route alone.

use super::pace::Pace;
use super::stretch::Stretch;
use super::{sys, Cursor, FlipMeta, Frame, Host, HostError, Input, Mapping};

/// One frame this host was asked to present.
pub struct Presented {
    pub flip: u64,
    pub width: u32,
    pub height: u32,
    /// The frame's own bytes, for the first [`KEPT`] flips, any flip the
    /// host was asked to keep, and the latest one; empty for the rest.
    pub pixels: Vec<u8>,
    uniform: bool,
}

/// How many flips from the start of a run keep their pixels.
///
/// A run that plays its movies presents thousands of 640x480 frames, and
/// keeping every one would hold gigabytes for tests that look at a handful.
// ponytail: the first frames, the latest, and the flips a test names with
// `keeping`. A test that wants every frame of a long run wants a digest instead.
pub const KEPT: usize = 16;

impl Presented {
    /// Whether every pixel in the frame is the same. A uniform frame is what a
    /// cleared surface looks like, so first light is the first frame that is
    /// not one.
    #[must_use]
    pub fn is_uniform(&self) -> bool {
        self.uniform
    }
}

/// A host that records instead of showing.
pub struct Headless {
    flips: u64,
    audio_block_count: u64,
    discard_history: bool,
    /// Every frame presented, in order.
    pub frames: Vec<Presented>,
    /// Every audio block mixed, in order. Mixing runs whether or not a device
    /// would have taken the samples.
    pub audio_blocks: Vec<Vec<i16>>,
    /// How many flips had been presented when each block was mixed.
    pub audio_flips: Vec<u64>,
    /// Input still to deliver, newest last, each keyed to the flip it belongs
    /// to.
    pending: Vec<(u64, Input)>,
    /// Flips whose pixels are kept however long the run goes on.
    keep: Vec<u64>,
    /// Every pointer shape the host was told of, with how many flips had
    /// been presented when it was (#139).
    pub shapes: Vec<(u64, Option<Cursor>)>,
}

impl Headless {
    #[must_use]
    pub fn new() -> Self {
        Self {
            flips: 0,
            audio_block_count: 0,
            discard_history: false,
            frames: Vec::new(),
            audio_blocks: Vec::new(),
            audio_flips: Vec::new(),
            pending: Vec::new(),
            keep: Vec::new(),
            shapes: Vec::new(),
        }
    }

    /// Discard frame, audio, and pointer-shape history instead of accumulating
    /// unbounded vectors across long-running headless sessions (#459).
    ///
    /// Counters (`flips()`, `audio_block_count()`) and input queuing stay intact.
    pub fn discard_history(&mut self) {
        self.discard_history = true;
        self.frames.clear();
        self.audio_blocks.clear();
        self.audio_flips.clear();
        self.shapes.clear();
    }

    /// Builder form of [`Self::discard_history`] (#459).
    #[must_use]
    pub fn with_discard_history(mut self) -> Self {
        self.discard_history();
        self
    }

    /// Total frames presented to this host.
    #[must_use]
    pub const fn flips(&self) -> u64 {
        self.flips
    }

    /// Total audio blocks received by this host.
    #[must_use]
    pub const fn audio_block_count(&self) -> u64 {
        self.audio_block_count
    }

    /// Keep these flips' pixels, wherever in the run they fall.
    #[must_use]
    pub fn keeping(mut self, flips: &[u64]) -> Self {
        self.keep.extend_from_slice(flips);
        self
    }

    /// A presented frame, by the flip it was presented at.
    #[must_use]
    pub fn frame(&self, flip: u64) -> Option<&Presented> {
        self.frames.iter().find(|f| f.flip == flip)
    }

    /// Queue the input a route asks for. Events are delivered at the flip they
    /// name; one that names a flip the run never reaches stays here, and the
    /// run reports it rather than losing it.
    pub fn queue(&mut self, events: Vec<(u64, Input)>) {
        self.pending.extend(events);
        self.pending.sort_by_key(|(flip, _)| *flip);
    }

    /// Route events that named a flip this run never reached.
    #[must_use]
    pub fn undelivered(&self) -> &[(u64, Input)] {
        &self.pending
    }
}

impl Default for Headless {
    fn default() -> Self {
        Self::new()
    }
}

fn is_uniform_bgra(pixels: &[u8]) -> bool {
    let (px, _) = pixels.as_chunks::<4>();
    let Some(&first) = px.first() else {
        return true;
    };
    let first_u32 = u32::from_ne_bytes(first);
    let quad = [
        first[0], first[1], first[2], first[3], first[0], first[1], first[2], first[3], first[0],
        first[1], first[2], first[3], first[0], first[1], first[2], first[3],
    ];
    let first_u128 = u128::from_ne_bytes(quad);
    let (quads, rem) = pixels.as_chunks::<16>();
    if !quads.iter().all(|&q| u128::from_ne_bytes(q) == first_u128) {
        return false;
    }
    rem.as_chunks::<4>()
        .0
        .iter()
        .all(|&p| u32::from_ne_bytes(p) == first_u32)
}

impl Host for Headless {
    fn present(&mut self, frame: &Frame<'_>) {
        if self.discard_history {
            self.flips += 1;
            return;
        }
        let row_bytes = (frame.width * 4) as usize;
        let byte_len = row_bytes * frame.height as usize;
        // The latest frame keeps its pixels until another replaces it; recycle
        // the evicted buffer directly so long headless runs avoid per-flip
        // megabyte allocations and page faults (#271).
        let mut pixels = if self.frames.len() > KEPT {
            match self.frames.last_mut() {
                Some(previous) if !self.keep.contains(&previous.flip) => {
                    let mut recycled = std::mem::take(&mut previous.pixels);
                    recycled.clear();
                    if recycled.capacity() < byte_len {
                        recycled.reserve(byte_len);
                    }
                    recycled
                }
                _ => Vec::with_capacity(byte_len),
            }
        } else {
            Vec::with_capacity(byte_len)
        };
        if frame.pitch as usize == row_bytes {
            pixels.extend_from_slice(&frame.pixels[..byte_len]);
        } else {
            for row in 0..frame.height {
                let start = (row * frame.pitch) as usize;
                let end = start + row_bytes;
                pixels.extend_from_slice(&frame.pixels[start..end]);
            }
        }
        let uniform = is_uniform_bgra(&pixels);
        self.frames.push(Presented {
            flip: self.flips,
            width: frame.width,
            height: frame.height,
            pixels,
            uniform,
        });
        self.flips += 1;
    }

    fn poll_input(&mut self, flip: u64) -> Vec<Input> {
        // Asked between flips, with the flip before (#215), it has nothing to
        // hand over: that flip's events went at the flip, and a later flip's
        // wait for theirs.
        let take = self.pending.partition_point(|(f, _)| *f <= flip);
        self.pending.drain(..take).map(|(_, e)| e).collect()
    }

    fn audio(&mut self, samples: &[i16]) {
        self.audio_block_count += 1;
        if self.discard_history {
            return;
        }
        self.audio_blocks.push(samples.to_vec());
        self.audio_flips.push(self.flips);
    }

    fn pointer_shape(&mut self, shape: Option<&Cursor>) {
        if self.discard_history {
            return;
        }
        self.shapes.push((self.flips, shape.cloned()));
    }

    fn map(&mut self, len: usize) -> Result<Mapping, HostError> {
        let (ptr, len) = sys::map_anon(len)?;
        // Safety: the mapping is live and this is its only owner.
        Ok(unsafe { Mapping::from_raw(ptr, len) })
    }
}

/// Stereo PCM output device fed by [`HeadlessAudio`] (#460).
pub trait AudioOutput {
    /// Enqueue one block of interleaved stereo `i16` PCM at [`crate::sound::RATE`].
    fn play(&self, samples: &[i16]);

    /// Cumulative times the audio device ran dry mid-sound.
    fn underruns(&self) -> u64;

    /// Pause or resume host audio playback without counting phantom underruns.
    fn set_paused(&self, paused: bool);
}

/// Platform default stereo PCM output device reusing the existing OS backends
/// (`MacAudio`, `LinuxAudio`, `WinAudio`) with zero new OS FFI (#460).
pub struct SystemAudio {
    #[cfg(target_os = "macos")]
    inner: super::mac_audio::MacAudio,
    #[cfg(target_os = "linux")]
    inner: super::linux_audio::LinuxAudio,
    #[cfg(windows)]
    inner: super::windows_audio::WinAudio,
}

impl SystemAudio {
    /// Open the host operating system's default stereo PCM output device.
    ///
    /// # Errors
    /// Returns [`HostError`] when the host operating system has no audio
    /// backend or the default output cannot be opened.
    pub fn open() -> Result<Self, HostError> {
        #[cfg(target_os = "macos")]
        {
            Ok(Self {
                inner: super::mac_audio::MacAudio::open()?,
            })
        }
        #[cfg(target_os = "linux")]
        {
            Ok(Self {
                inner: super::linux_audio::LinuxAudio::open()?,
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                inner: super::windows_audio::WinAudio::open()?,
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            Err(HostError::Unsupported(
                "this operating system has no audio backend yet",
            ))
        }
    }
}

impl AudioOutput for SystemAudio {
    fn play(&self, samples: &[i16]) {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        self.inner.play(samples);
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        let _ = samples;
    }

    fn underruns(&self) -> u64 {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        {
            self.inner.underruns()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            0
        }
    }

    fn set_paused(&self, paused: bool) {
        #[cfg(any(target_os = "macos", target_os = "linux", windows))]
        self.inner.set_paused(paused);
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        let _ = paused;
    }
}

/// Composable [`Host`] wrapper that pairs a headless host with local audio
/// playback and real-time pacing/stretching for `--headless --audio` (#460).
pub struct HeadlessAudio<H = Headless, A = SystemAudio> {
    inner: H,
    device: A,
    pace: Pace,
    stretch: Stretch,
    /// When `true`, an outer wrapper (such as [`crate::control::ControlHost`])
    /// owns all wall-clock pacing so `HeadlessAudio` skips internal `Pace` /
    /// `hold_mixed` sleeps and plays mixed blocks straight to `device`.
    external_pace: bool,
}

impl<H, A> HeadlessAudio<H, A> {
    /// Wrap `inner` with an already-open [`AudioOutput`] device.
    #[must_use]
    pub fn new(inner: H, device: A) -> Self {
        Self {
            inner,
            device,
            pace: Pace::new(),
            stretch: Stretch::default(),
            external_pace: false,
        }
    }

    /// Delegate wall-clock pacing to an outer wrapper (such as
    /// [`crate::control::ControlHost`] under `--headless --control --audio`).
    pub fn set_external_pace(&mut self, external: bool) {
        self.external_pace = external;
    }

    /// Builder form of [`Self::set_external_pace`].
    #[must_use]
    pub fn with_external_pace(mut self) -> Self {
        self.external_pace = true;
        self
    }

    /// Enable or disable uncapped execution on this wrapper's pacer.
    pub fn set_uncapped(&mut self, uncapped: bool) {
        self.pace.set_uncapped(uncapped);
    }

    /// Borrow the wrapped host.
    #[must_use]
    pub fn inner(&self) -> &H {
        &self.inner
    }

    /// Mutably borrow the wrapped host.
    pub fn inner_mut(&mut self) -> &mut H {
        &mut self.inner
    }

    /// Recover the wrapped host and drop the audio device.
    #[must_use]
    pub fn into_inner(self) -> H {
        self.inner
    }
}

impl<H> HeadlessAudio<H, SystemAudio> {
    /// Open the platform's default audio output and wrap `inner`.
    ///
    /// Returns the original `inner` host alongside the error so callers can
    /// fall back cleanly to silent headless execution when no device exists.
    ///
    /// # Errors
    /// Returns `(HostError, inner)` if [`SystemAudio::open`] fails.
    pub fn open(inner: H) -> Result<Self, (HostError, H)> {
        match SystemAudio::open() {
            Ok(device) => Ok(Self::new(inner, device)),
            Err(err) => Err((err, inner)),
        }
    }
}

impl<H: Host, A: AudioOutput> Host for HeadlessAudio<H, A> {
    fn present(&mut self, frame: &Frame<'_>) {
        self.inner.present(frame);
    }

    fn poll_input(&mut self, flip: u64) -> Vec<Input> {
        self.inner.poll_input(flip)
    }

    fn audio(&mut self, samples: &[i16]) {
        self.inner.audio(samples);
        if self.external_pace {
            self.device.play(samples);
        } else {
            let stretched = self.stretch.block(samples, self.pace.hold_mixed());
            self.device.play(&stretched);
        }
    }

    fn map(&mut self, len: usize) -> Result<Mapping, HostError> {
        self.inner.map(len)
    }

    fn show_pointer(&mut self, show: bool) {
        self.inner.show_pointer(show);
    }

    fn free_mouse(&mut self) {
        self.inner.free_mouse();
    }

    fn put_pointer(&mut self, x: i32, y: i32) {
        self.inner.put_pointer(x, y);
    }

    fn pointer_shape(&mut self, shape: Option<&Cursor>) {
        self.inner.pointer_shape(shape);
    }

    fn closes(&self) -> u32 {
        self.inner.closes()
    }

    fn audio_underruns(&self) -> Option<u64> {
        Some(self.device.underruns())
    }

    fn pace(&mut self, declared_nanos: u64) -> f64 {
        if self.external_pace {
            1.0
        } else {
            self.pace.hold(declared_nanos)
        }
    }

    fn is_paced(&self) -> bool {
        !self.external_pace
    }

    fn pace_sleep_nanos(&self) -> u64 {
        if self.external_pace {
            0
        } else {
            self.pace.slept_total_nanos()
        }
    }

    fn pump(&mut self) {
        self.inner.pump();
    }

    fn set_paused(&mut self, paused: bool) {
        if !self.external_pace {
            self.pace.set_paused(paused);
        }
        self.device.set_paused(paused);
        self.inner.set_paused(paused);
    }

    fn observe_flip(&mut self, meta: &FlipMeta) {
        self.inner.observe_flip(meta);
    }

    fn observe_route_inputs(&mut self, inputs: &[Input], route_remaining: usize) {
        self.inner.observe_route_inputs(inputs, route_remaining);
    }

    fn take_route_abort(&mut self) -> bool {
        self.inner.take_route_abort()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycles_evicted_pixel_buffer_and_preserves_kept_flips() {
        let kept_flip = (KEPT + 2) as u64;
        let mut host = Headless::new().keeping(&[kept_flip]);
        let buf = vec![0x42u8; 8 * 8 * 4];
        let frame = Frame {
            width: 8,
            height: 8,
            pitch: 32,
            pixels: &buf,
        };

        for _ in 0..=(KEPT + 4) {
            host.present(&frame);
        }

        // First `KEPT` frames retain their pixels.
        for i in 0..KEPT {
            assert_eq!(host.frames[i].pixels.len(), 256);
        }
        // Evicted frames past `KEPT` (not in `keep` and not latest) are empty.
        assert!(host.frames[KEPT].pixels.is_empty());
        assert!(host.frames[KEPT + 1].pixels.is_empty());
        assert_eq!(host.frames[kept_flip as usize].pixels.len(), 256);
        assert!(host.frames[KEPT + 3].pixels.is_empty());
        assert_eq!(host.frames.last().unwrap().pixels.len(), 256);

        // Next present recycles the latest evicted buffer's allocation directly.
        let prev_ptr = host.frames.last().unwrap().pixels.as_ptr();
        host.present(&frame);
        assert!(host.frames[host.frames.len() - 2].pixels.is_empty());
        assert_eq!(host.frames.last().unwrap().pixels.as_ptr(), prev_ptr);
    }

    #[test]
    fn padded_and_dense_present_match_and_uniformity_scan_handles_every_position() {
        let mut host = Headless::new();
        // Padded 3x2 frame (pitch 16 > width*4 = 12).
        let mut padded = vec![0u8; 32];
        for row in 0..2 {
            for px in 0..3 {
                padded[row * 16 + px * 4..row * 16 + px * 4 + 4].copy_from_slice(&[1, 2, 3, 0xff]);
            }
            // Junk in pitch padding must not affect pixels or uniformity.
            padded[row * 16 + 12..row * 16 + 16].copy_from_slice(&[9, 9, 9, 9]);
        }
        host.present(&Frame {
            width: 3,
            height: 2,
            pitch: 16,
            pixels: &padded,
        });
        assert!(host.frames[0].is_uniform());
        assert_eq!(host.frames[0].pixels.len(), 24);

        // Check `is_uniform_bgra` across lengths 0..=19 pixels and every differing position.
        assert!(is_uniform_bgra(&[]));
        for count in 1..=19usize {
            let mut pixels = Vec::with_capacity(count * 4);
            for _ in 0..count {
                pixels.extend_from_slice(&[0x10, 0x20, 0x30, 0xff]);
            }
            assert!(is_uniform_bgra(&pixels), "count={count}");
            for diff in 0..count {
                if count == 1 {
                    continue;
                }
                let mut mutated = pixels.clone();
                mutated[diff * 4 + (diff % 4)] ^= 1;
                assert!(!is_uniform_bgra(&mutated), "count={count} diff={diff}");
            }
        }
    }

    #[test]
    fn discard_history_bounds_memory_counts_accurately_and_matches_determinism(
    ) -> Result<(), String> {
        let mut bounded = Headless::new();
        bounded.discard_history();
        let buf = vec![0x33u8; 8 * 8 * 4];
        let frame = Frame {
            width: 8,
            height: 8,
            pitch: 32,
            pixels: &buf,
        };
        let samples = vec![123i16; 512];
        for _ in 0..64 {
            bounded.present(&frame);
            bounded.audio(&samples);
            bounded.pointer_shape(Some(&Cursor::none()));
        }
        assert!(bounded.frames.is_empty());
        assert!(bounded.audio_blocks.is_empty());
        assert!(bounded.audio_flips.is_empty());
        assert!(bounded.shapes.is_empty());
        assert_eq!(bounded.flips(), 64);
        assert_eq!(bounded.audio_block_count(), 64);

        // Determinism parity on stub guest: discarding history yields bit-exact digest & counts.
        let cli = crate::cli::Cli {
            headless: true,
            stub: true,
            ..crate::cli::Cli::default()
        };
        let mut normal_host = Headless::new();
        let (f_norm, log_norm, d_norm) =
            crate::run::run_digested(&crate::Title::STUB, &cli, &mut normal_host, 100_000)
                .map_err(|e| e.to_string())?;
        let mut discard_host = Headless::new().with_discard_history();
        let (f_disc, log_disc, d_disc) =
            crate::run::run_digested(&crate::Title::STUB, &cli, &mut discard_host, 100_000)
                .map_err(|e| e.to_string())?;
        let _ = std::fs::remove_dir_all(log_norm.dir());
        let _ = std::fs::remove_dir_all(log_disc.dir());

        assert_eq!(f_norm, f_disc);
        assert_eq!(d_norm, d_disc);
        assert!(discard_host.frames.is_empty());
        assert!(discard_host.audio_blocks.is_empty());
        assert_eq!(discard_host.flips(), normal_host.flips());
        assert_eq!(
            discard_host.audio_block_count(),
            normal_host.audio_block_count()
        );
        Ok(())
    }

    #[test]
    fn headless_audio_forwards_host_calls_pauses_and_preserves_determinism() -> Result<(), String> {
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct FakeAudioState {
            played: Vec<Vec<i16>>,
            pauses: Vec<bool>,
            underruns: u64,
        }

        #[derive(Clone, Default)]
        struct FakeAudio(Arc<Mutex<FakeAudioState>>);

        impl AudioOutput for FakeAudio {
            fn play(&self, samples: &[i16]) {
                let mut guard = self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.played.push(samples.to_vec());
            }

            fn underruns(&self) -> u64 {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .underruns
            }

            fn set_paused(&self, paused: bool) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pauses
                    .push(paused);
            }
        }

        let sink = FakeAudio::default();
        {
            let mut guard = sink
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.underruns = 3;
        }
        let mut host = HeadlessAudio::new(Headless::new(), sink.clone());
        host.set_uncapped(true);
        assert!(host.is_paced());
        assert_eq!(host.audio_underruns(), Some(3));

        let buf = vec![0x55u8; 4 * 4 * 4];
        host.present(&Frame {
            width: 4,
            height: 4,
            pitch: 16,
            pixels: &buf,
        });
        host.audio(&[100, -100, 200, -200]);
        host.set_paused(true);
        host.set_paused(false);
        assert_eq!(host.inner().flips(), 1);
        assert_eq!(host.inner().audio_block_count(), 1);
        assert_eq!(host.inner().audio_blocks, vec![vec![100, -100, 200, -200]]);
        {
            let guard = sink
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert_eq!(guard.played, vec![vec![100, -100, 200, -200]]);
            assert_eq!(guard.pauses, vec![true, false]);
        }

        // Determinism parity on stub guest vs plain Headless.
        let cli = crate::cli::Cli {
            headless: true,
            stub: true,
            ..crate::cli::Cli::default()
        };
        let mut plain = Headless::new();
        let (f_plain, log_plain, d_plain) =
            crate::run::run_digested(&crate::Title::STUB, &cli, &mut plain, 100_000)
                .map_err(|e| e.to_string())?;
        let det_sink = FakeAudio::default();
        let mut with_audio = HeadlessAudio::new(Headless::new(), det_sink.clone());
        with_audio.set_uncapped(true);
        let (f_audio, log_audio, d_audio) =
            crate::run::run_digested(&crate::Title::STUB, &cli, &mut with_audio, 100_000)
                .map_err(|e| e.to_string())?;
        let _ = std::fs::remove_dir_all(log_plain.dir());
        let _ = std::fs::remove_dir_all(log_audio.dir());

        assert_eq!(f_plain, f_audio);
        assert_eq!(d_plain, d_audio);
        assert_eq!(plain.flips(), with_audio.inner().flips());
        assert_eq!(plain.audio_blocks, with_audio.inner().audio_blocks);
        let played = det_sink
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .played
            .clone();
        assert_eq!(played, plain.audio_blocks);
        Ok(())
    }

    #[test]
    fn headless_audio_with_external_pace_under_control_host_never_stalls_across_modes(
    ) -> Result<(), String> {
        use crate::control::{Command, ControlConfig, ControlHost, ExecMode, InputOwner};
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        #[derive(Default)]
        struct FakeAudioState {
            played_blocks: usize,
            pauses: Vec<bool>,
        }

        #[derive(Clone, Default)]
        struct FakeAudio(Arc<Mutex<FakeAudioState>>);

        impl AudioOutput for FakeAudio {
            fn play(&self, _samples: &[i16]) {
                let mut guard = self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.played_blocks += 1;
            }

            fn underruns(&self) -> u64 {
                0
            }

            fn set_paused(&self, paused: bool) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pauses
                    .push(paused);
            }
        }

        let sink = FakeAudio::default();
        // Do NOT call `set_uncapped(true)`: external_pace delegates 100% of pacing to ControlHost.
        let headless_audio = HeadlessAudio::new(Headless::new(), sink.clone()).with_external_pace();
        assert!(!headless_audio.is_paced());
        assert_eq!(headless_audio.pace_sleep_nanos(), 0);

        let mut control = ControlHost::new(
            headless_audio,
            ControlConfig {
                mode: ExecMode::Step,
                owner: InputOwner::Agent,
                step_uncapped: true,
                pace: 1.0,
                ..ControlConfig::default()
            },
        );
        let bus = control.bus();

        let block = vec![123i16; crate::sound::BLOCK_FRAMES * 2];

        // (a) Uncapped route pre-roll + Step burst with 40 audio blocks (~1.86s declared audio)
        // must complete immediately without sleeping in real time.
        let start_uncapped = Instant::now();
        let mut declared_nanos = 0u64;
        for flip in 0..40u64 {
            declared_nanos += 46_439_909;
            let _ = control.pace(declared_nanos);
            control.audio(&block);
            control.observe_flip(&FlipMeta {
                flip,
                clock_nanos: declared_nanos,
                cursor: (flip + 1) * 1000,
                instructions_passed: 0,
                pointer_shown: true,
                pointer_pos: (0, 0),
                route_active: true,
                route_remaining: (40 - flip) as usize,
            });
        }
        let elapsed_uncapped = start_uncapped.elapsed();
        assert!(
            elapsed_uncapped < Duration::from_millis(250),
            "uncapped pre-roll with 1.86s of audio slept unexpectedly: {elapsed_uncapped:?}"
        );
        assert_eq!(control.inner().pace_sleep_nanos(), 0);

        // (b) Transition to Live at 1.0x and 2.0x with interleaved pace() + audio() calls
        // must NOT stall or accumulate runaway sleep from HeadlessAudio's internal pacer.
        let r_live = bus.dispatch(Command::SetMode {
            mode: ExecMode::Live,
            step_uncapped: None,
            pace_route: None,
        });
        if !r_live.ok {
            return Err(r_live.error.unwrap_or_else(|| "SetMode failed".to_owned()));
        }

        let start_live_1x = Instant::now();
        // 3 flips * 16 ms = 48 ms declared at 1.0x -> ~32 ms real sleep (first flip anchors).
        for step in 0..3u64 {
            declared_nanos += 16_000_000;
            let _ = control.pace(declared_nanos);
            control.audio(&block);
            control.observe_flip(&FlipMeta {
                flip: 40 + step,
                clock_nanos: declared_nanos,
                cursor: (41 + step) * 1000,
                instructions_passed: 0,
                pointer_shown: true,
                pointer_pos: (0, 0),
                route_active: false,
                route_remaining: 0,
            });
        }
        let elapsed_1x = start_live_1x.elapsed();
        assert!(
            elapsed_1x < Duration::from_millis(300),
            "Live 1.0x stalled after pre-roll: {elapsed_1x:?}"
        );

        let r_pace2 = bus.dispatch(Command::SetPace(2.0));
        if !r_pace2.ok {
            return Err(r_pace2.error.unwrap_or_else(|| "SetPace failed".to_owned()));
        }
        let start_live_2x = Instant::now();
        // 4 flips * 16 ms = 64 ms declared at 2.0x -> ~24 ms real sleep (first flip re-anchors).
        for step in 0..4u64 {
            declared_nanos += 16_000_000;
            let _ = control.pace(declared_nanos);
            control.audio(&block);
            control.observe_flip(&FlipMeta {
                flip: 43 + step,
                clock_nanos: declared_nanos,
                cursor: (44 + step) * 1000,
                instructions_passed: 0,
                pointer_shown: true,
                pointer_pos: (0, 0),
                route_active: false,
                route_remaining: 0,
            });
        }
        let elapsed_2x = start_live_2x.elapsed();
        assert!(
            elapsed_2x < Duration::from_millis(300),
            "Live 2.0x stalled with interleaved audio: {elapsed_2x:?}"
        );

        // Pausing still forwards to the audio output device, and all 47 blocks reached both device & ring.
        control.set_paused(true);
        control.set_paused(false);
        assert_eq!(bus.latest_audio_seq(), 47);
        let guard = sink
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(guard.played_blocks, 47);
        assert_eq!(guard.pauses, vec![true, false]);
        Ok(())
    }
}
