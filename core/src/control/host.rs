//! Composable [`ControlHost<H>`] decorator over any [`Host`] (#308).
//!
//! Wraps [`crate::host::headless::Headless`] or any native window backend
//! (`MacWindow` / `LinuxWindow` / `WinWindow`) without touching guest state.
//! Embeds `#296`'s pause-compensated [`crate::host::telemetry::Telemetry`],
//! pumps the wrapped window at 60 Hz (`16 ms` `condvar.wait_timeout`) while
//! paused in `Step` mode so the OS window never beachballs, enforces
//! equal-citizen [`InputOwner`] arbitration, and drives [`super::timeline::Timeline`]
//! events deterministically at flip boundaries and between-flip polls.

use super::bus::{ControlBus, ControlConfig};
use crate::host::pace::Pace;
use crate::host::telemetry::FpsReport;
use crate::host::{Cursor, FlipMeta, Frame, Host, HostError, Input, Mapping};
use crate::machine::Finish;

/// Drop guard that notifies any blocked clients if [`ControlHost`] unwinds or
/// drops without an explicit [`ControlHost::mark_finished`] call.
struct FinishGuard(ControlBus);

impl Drop for FinishGuard {
    fn drop(&mut self) {
        self.0.mark_dropped();
    }
}

/// Composable [`Host`] wrapper uniting human play, live agent control, and
/// piped TAS/route tasks.
pub struct ControlHost<H> {
    inner: H,
    bus: ControlBus,
    _finish_guard: FinishGuard,
    defer_pause: bool,
    last_clock_nanos: u64,
    last_flip_observed: Option<u64>,
    polls_since_flip: u64,
    host_paused: bool,
    pace_anchor_declared: Option<u64>,
    pace_anchor_scaled: u64,
    wall_pace: Pace,
    wall_pace_anchored: bool,
    last_pace_epoch: u64,
    last_reset_epoch: u64,
    staged_bgra: Vec<u8>,
    staged_size: (u32, u32),
    staged_valid: bool,
}

impl<H> ControlHost<H> {
    #[must_use]
    pub fn new(inner: H, config: ControlConfig) -> Self {
        Self::with_bus(inner, ControlBus::new(config))
    }

    #[must_use]
    pub fn with_bus(inner: H, bus: ControlBus) -> Self {
        let guard = FinishGuard(bus.clone());
        let last_reset_epoch = bus.runtime_reset_epoch();
        Self {
            inner,
            bus,
            _finish_guard: guard,
            defer_pause: false,
            last_clock_nanos: 0,
            last_flip_observed: None,
            polls_since_flip: 0,
            host_paused: false,
            pace_anchor_declared: None,
            pace_anchor_scaled: 0,
            wall_pace: Pace::new(),
            wall_pace_anchored: false,
            last_pace_epoch: 0,
            last_reset_epoch,
            staged_bgra: Vec::new(),
            staged_size: (0, 0),
            staged_valid: false,
        }
    }

    /// Defer the `Step`/pause blocking loop to [`service_flip_boundary`] so
    /// read-only `&Machine` inspection requests can be served while paused
    /// without deadlocking (#309).
    #[must_use]
    pub fn with_deferred_pause(mut self, defer: bool) -> Self {
        self.defer_pause = defer;
        self
    }

    /// Clone a thread-safe handle to this host's [`ControlBus`].
    #[must_use]
    pub fn bus(&self) -> ControlBus {
        self.bus.clone()
    }

    #[must_use]
    pub fn inner(&self) -> &H {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut H {
        &mut self.inner
    }

    #[must_use]
    pub fn into_inner(self) -> H {
        self.inner
    }

    /// Mark the run finished with its final [`Finish`] and `state_digest()`.
    pub fn mark_finished(&self, finish: &Finish, digest: &str) {
        self.bus.mark_finished(finish, digest);
    }

    /// Live `#296` telemetry report collected by this control host.
    #[must_use]
    pub fn telemetry_report(&self, window: Option<(u64, u64)>) -> FpsReport {
        self.bus.telemetry_report(window)
    }

    fn reset_local_anchors(&mut self, epoch: u64, clock_nanos: u64) {
        self.last_clock_nanos = clock_nanos;
        self.last_flip_observed = None;
        self.polls_since_flip = 0;
        self.pace_anchor_declared = None;
        self.wall_pace_anchored = false;
        self.staged_bgra.clear();
        self.staged_size = (0, 0);
        self.staged_valid = false;
        self.last_reset_epoch = epoch;
    }

    fn sync_runtime_reset(&mut self) {
        let (epoch, clock_nanos) = self.bus.runtime_reset_state();
        if epoch != self.last_reset_epoch {
            self.reset_local_anchors(epoch, clock_nanos);
        }
    }

    fn stage_frame(&mut self, frame: &Frame<'_>) {
        let row_bytes = (frame.width as usize).saturating_mul(4);
        let total_bytes = row_bytes.saturating_mul(frame.height as usize);
        let pitch = frame.pitch as usize;
        self.staged_bgra.clear();
        if total_bytes == 0 || pitch < row_bytes {
            self.staged_size = (frame.width, frame.height);
            self.staged_valid = false;
            return;
        }
        self.staged_bgra.reserve(total_bytes);
        if pitch == row_bytes {
            if let Some(src) = frame.pixels.get(..total_bytes) {
                self.staged_bgra.extend_from_slice(src);
                self.staged_size = (frame.width, frame.height);
                self.staged_valid = true;
            } else {
                self.staged_valid = false;
            }
        } else {
            let mut ok = true;
            for row in 0..frame.height as usize {
                let start = row * pitch;
                if let Some(src) = frame.pixels.get(start..start + row_bytes) {
                    self.staged_bgra.extend_from_slice(src);
                } else {
                    ok = false;
                    break;
                }
            }
            self.staged_size = (frame.width, frame.height);
            self.staged_valid = ok;
        }
    }
}

impl<H: Host> ControlHost<H> {
    /// Reset per-run staging, pacing, and telemetry anchors across an
    /// outer-loop Tier-1 rewind (#309, #349, #408).
    pub fn reset_for_rewind(&mut self) {
        self.inner.pointer_shape(None);
        let pace_sleep = self.pace_sleep_nanos();
        let epoch = self.bus.rebaseline_for_rewind(pace_sleep);
        self.reset_local_anchors(epoch, 0);
    }

    fn set_host_paused(&mut self, paused: bool) {
        if self.host_paused != paused {
            self.host_paused = paused;
            self.wall_pace.set_paused(paused);
            self.wall_pace_anchored = false;
            self.inner.set_paused(paused);
            self.bus.set_telemetry_paused(paused);
        }
    }
}

impl<H: Host> Host for ControlHost<H> {
    fn present(&mut self, frame: &Frame<'_>) {
        self.sync_runtime_reset();
        self.stage_frame(frame);
        self.inner.present(frame);
    }

    fn poll_input(&mut self, flip: u64) -> Vec<Input> {
        self.sync_runtime_reset();
        let human = self.inner.poll_input(flip);

        let poll_index = if self.last_flip_observed == Some(flip) {
            let idx = self.polls_since_flip;
            self.polls_since_flip = self.polls_since_flip.saturating_add(1);
            idx
        } else {
            self.last_flip_observed = Some(flip);
            self.polls_since_flip = 1;
            0
        };

        let declared_ms = self.last_clock_nanos / 1_000_000;
        self.bus
            .poll_input_step(flip, poll_index, declared_ms, human)
    }

    fn audio(&mut self, samples: &[i16]) {
        self.bus.push_audio(samples);
        self.inner.audio(samples);
    }

    fn map(&mut self, len: usize) -> Result<Mapping, HostError> {
        self.inner.map(len)
    }

    fn show_pointer(&mut self, show: bool) {
        self.inner.show_pointer(show);
        self.bus.set_pointer_shown(show);
    }

    fn free_mouse(&mut self) {
        self.inner.free_mouse();
    }

    fn put_pointer(&mut self, x: i32, y: i32) {
        self.inner.put_pointer(x, y);
        self.bus.set_pointer(x, y);
    }

    fn pointer_shape(&mut self, shape: Option<&Cursor>) {
        self.inner.pointer_shape(shape);
        let blank = shape.is_some_and(Cursor::is_blank);
        self.bus.set_cursor_blank(blank);
    }

    fn closes(&self) -> u32 {
        let rewind_close = if self.bus.is_rewind_aborting() { 2 } else { 0 };
        self.inner
            .closes()
            .saturating_add(self.bus.force_closes())
            .saturating_add(rewind_close)
    }

    fn audio_underruns(&self) -> Option<u64> {
        self.inner.audio_underruns()
    }

    fn pace(&mut self, declared_nanos: u64) -> f64 {
        let snap = self.bus.pace_snapshot();
        if snap.runtime_reset_epoch != self.last_reset_epoch {
            self.reset_local_anchors(snap.runtime_reset_epoch, snap.reset_clock_nanos);
        }
        self.last_clock_nanos = declared_nanos;

        if snap.uncapped {
            self.pace_anchor_declared = Some(declared_nanos);
            self.wall_pace_anchored = false;
            self.last_pace_epoch = snap.pace_epoch;
            return 1.0;
        }

        let epoch_changed = snap.pace_epoch != self.last_pace_epoch;
        self.last_pace_epoch = snap.pace_epoch;

        let (backward, delta) = match self.pace_anchor_declared {
            None => (true, 0),
            Some(prev) if declared_nanos < prev => (true, 0),
            Some(prev) => (false, declared_nanos - prev),
        };
        let scaled_delta = if (snap.pace - 1.0).abs() < 1e-6 {
            delta
        } else {
            (delta as f64 / snap.pace) as u64
        };
        let scaled = self.pace_anchor_scaled.saturating_add(scaled_delta);
        self.pace_anchor_declared = Some(declared_nanos);
        self.pace_anchor_scaled = scaled;

        let inner_pace = self.inner.pace(scaled);

        // Windowed hosts already enforce wall-clock pacing in `inner.pace`.
        // For unpaced hosts (`Headless`), enforce wall-clock `declared / pace`
        // in `Live` mode (while unpaused and not replaying a route) so `/watch`
        // honors the pace slider instead of running uncapped (#325).
        if !self.inner.is_paced() && snap.wall_pace_live {
            if !self.wall_pace_anchored || epoch_changed || backward {
                self.wall_pace.resync(scaled);
                self.wall_pace_anchored = true;
                return 1.0;
            }
            return self.wall_pace.hold(scaled);
        }

        self.wall_pace_anchored = false;
        inner_pace
    }

    fn is_paced(&self) -> bool {
        self.inner.is_paced()
    }

    fn pace_sleep_nanos(&self) -> u64 {
        self.inner
            .pace_sleep_nanos()
            .saturating_add(self.wall_pace.slept_total_nanos())
    }

    fn pump(&mut self) {
        self.inner.pump();
    }

    fn set_paused(&mut self, paused: bool) {
        self.set_host_paused(paused);
    }

    fn observe_flip(&mut self, meta: &FlipMeta) {
        self.sync_runtime_reset();
        self.last_clock_nanos = meta.clock_nanos;
        self.last_flip_observed = Some(meta.flip);
        self.polls_since_flip = 0;

        self.inner.observe_flip(meta);
        let underruns = self.inner.audio_underruns();
        let pace_sleep = self.pace_sleep_nanos();
        let staged = self.staged_valid.then_some((
            self.staged_bgra.as_slice(),
            self.staged_size.0,
            self.staged_size.1,
        ));
        let wait_completed =
            self.bus
                .observe_flip(meta, staged, underruns, pace_sleep, self.defer_pause);

        if !self.defer_pause {
            let bus = self.bus.clone();
            bus.pause_loop(self, None, meta.route_active, wait_completed);
        }
    }

    fn observe_route_inputs(&mut self, inputs: &[Input], route_remaining: usize) {
        self.inner.observe_route_inputs(inputs, route_remaining);
        self.bus.observe_route_inputs(inputs, route_remaining);
    }

    fn take_route_abort(&mut self) -> bool {
        self.bus.take_route_abort_pending() || self.inner.take_route_abort()
    }
}

/// Machine-boundary flip observer invoked from `Machine::observe_flip` when
/// [`ControlHost::with_deferred_pause`] is enabled (#309, #313).
///
/// Serves read-only `&Machine` inspect requests, instant live `LLSNAP v2`
/// snapshot/restore/rewind requests, completes Tier-1 rewind replays at their
/// exact target flip, and runs the 60 Hz pause-pump loop while continuing to
/// answer queries with zero deadlock.
pub fn service_flip_boundary(
    bus: &ControlBus,
    machine: &mut crate::machine::Machine,
    host: &mut dyn Host,
) {
    let rec_len = machine
        .recording
        .as_ref()
        .map_or(0, crate::route::Route::len);
    bus.update_machine_meta(rec_len);
    let _ = bus.drain_route_abort(machine);
    let _ = bus.complete_rewind_if_reached(machine);
    bus.drain_inspects(machine);
    bus.drain_snapshots(machine, host);
    bus.pause_loop(host, Some(machine), false, false);
}

#[cfg(test)]
pub(crate) fn render_3x3_cursor_bgra(w: u32, h: u32, cx: i32, cy: i32) -> Vec<u8> {
    let mut bgra = vec![0x10u8; (w * h * 4) as usize];
    for dy in -1..=1 {
        for dx in -1..=1 {
            let x = cx + dx;
            let y = cy + dy;
            if (0..w as i32).contains(&x) && (0..h as i32).contains(&y) {
                let i = ((y as u32 * w + x as u32) * 4) as usize;
                bgra[i..i + 4].copy_from_slice(&[0, 255, 0, 255]);
            }
        }
    }
    bgra
}

#[cfg(test)]
pub(crate) fn find_green_cursor_centroid(bgra: &[u8], w: u32, h: u32) -> (i32, i32) {
    let (mut sx, mut sy, mut n) = (0i64, 0i64, 0i64);
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            if bgra[i] == 0 && bgra[i + 1] == 255 && bgra[i + 2] == 0 {
                sx += i64::from(x);
                sy += i64::from(y);
                n += 1;
            }
        }
    }
    assert!(n > 0, "cursor pixels missing");
    ((sx / n) as i32, (sy / n) as i32)
}

#[cfg(test)]
pub(crate) fn png_crosshair_red_center(png: &[u8]) -> (i32, i32) {
    let (w, h, rgb) = crate::png::decode_png_to_rgb(png);
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 3) as usize;
            if rgb[i] == 255 && rgb[i + 1] == 0 && rgb[i + 2] == 0 {
                return (x as i32, y as i32);
            }
        }
    }
    panic!("crosshair center pixel not found");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use crate::control::bus::{Command, ExecMode, InputOwner, WaitResult};
    use crate::control::timeline::Action;
    use crate::guest::GuestMem;
    use crate::host::headless::Headless;
    use crate::host::Button;
    use crate::machine::Machine;
    use crate::route::Route;
    use crate::runlog::RunLog;
    use crate::stub;
    use crate::Title;
    use std::time::Duration;

    struct FakeWindowHost {
        inner: Headless,
        human_events: Vec<Input>,
        pumps: usize,
        pauses: Vec<bool>,
        closes: u32,
    }

    impl FakeWindowHost {
        fn new(human_events: Vec<Input>) -> Self {
            Self {
                inner: Headless::new(),
                human_events,
                pumps: 0,
                pauses: Vec::new(),
                closes: 0,
            }
        }
    }

    impl Host for FakeWindowHost {
        fn present(&mut self, frame: &Frame<'_>) {
            self.inner.present(frame);
        }
        fn poll_input(&mut self, _flip: u64) -> Vec<Input> {
            std::mem::take(&mut self.human_events)
        }
        fn audio(&mut self, samples: &[i16]) {
            self.inner.audio(samples);
        }
        fn map(&mut self, len: usize) -> Result<Mapping, HostError> {
            self.inner.map(len)
        }
        fn closes(&self) -> u32 {
            self.closes
        }
        fn is_paced(&self) -> bool {
            true
        }
        fn pump(&mut self) {
            self.pumps += 1;
        }
        fn set_paused(&mut self, paused: bool) {
            self.pauses.push(paused);
        }
    }

    #[test]
    fn owner_switching_arbitrates_agent_human_and_shared_inputs() {
        let mut host = ControlHost::new(
            FakeWindowHost::new(vec![
                Input::Move { x: 10, y: 20 },
                Input::Down(Button::Left),
                Input::Close,
            ]),
            ControlConfig {
                mode: ExecMode::Live,
                owner: InputOwner::Agent,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();

        // Agent mode: ignores stray human mouse/keys, still forwards Close,
        // and delivers scheduled agent actions.
        assert!(
            bus.dispatch(Command::Act {
                action: Action::Move {
                    x: 300,
                    y: 200,
                    glide_flips: 1,
                },
                auto_step: false,
            })
            .ok
        );
        let got = host.poll_input(0);
        assert_eq!(got, [Input::Close, Input::Move { x: 300, y: 200 }]);

        // Human mode: forwards human inputs directly, does not inject agent actions.
        assert!(bus.dispatch(Command::SetOwner(InputOwner::Human)).ok);
        host.inner_mut().human_events = vec![
            Input::Move { x: 50, y: 60 },
            Input::Key {
                code: 0x39,
                down: true,
            },
        ];
        assert!(
            bus.dispatch(Command::Act {
                action: Action::Move {
                    x: 400,
                    y: 400,
                    glide_flips: 1,
                },
                auto_step: false,
            })
            .ok
        );
        let got = host.poll_input(1);
        assert_eq!(
            got,
            [
                Input::Move { x: 50, y: 60 },
                Input::Key {
                    code: 0x39,
                    down: true,
                },
            ]
        );

        // Shared mode: merges both human and previously queued agent inputs cleanly.
        assert!(bus.dispatch(Command::SetOwner(InputOwner::Shared)).ok);
        host.inner_mut().human_events = vec![Input::Down(Button::Right)];
        let got = host.poll_input(2);
        assert_eq!(
            got,
            [Input::Down(Button::Right), Input::Move { x: 400, y: 400 }]
        );
    }

    #[test]
    fn step_mode_pauses_pumps_at_60hz_and_releases_cleanly_on_step() {
        let mut host = ControlHost::new(
            FakeWindowHost::new(Vec::new()),
            ControlConfig {
                mode: ExecMode::Step,
                owner: InputOwner::Agent,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();

        let pixels = vec![0x44u8; 4 * 4 * 4];
        host.present(&Frame {
            width: 4,
            height: 4,
            pitch: 16,
            pixels: &pixels,
        });

        let waiter_bus = bus.clone();
        let releaser = std::thread::spawn(move || {
            let st = waiter_bus.wait_until_paused(Some(Duration::from_secs(2)));
            assert!(st.paused);
            assert_eq!(st.flip, Some(0));
            // Give the pause loop time for at least one 16ms pump tick.
            std::thread::sleep(Duration::from_millis(45));
            let resp = waiter_bus.dispatch(Command::Step { flips: 1 });
            assert!(resp.ok);
        });

        host.observe_flip(&FlipMeta {
            flip: 0,
            clock_nanos: 16_000_000,
            cursor: 100,
            instructions_passed: 0,
            pointer_shown: true,
            pointer_pos: (0, 0),
            route_active: false,
            route_remaining: 0,
        });
        releaser.join().unwrap();

        assert!(host.inner().pumps >= 1, "window pumped while paused");
        assert_eq!(host.inner().pauses, [true, false]);
    }

    #[test]
    fn preroll_route_skips_pause_until_first_post_route_flip() {
        let mut host = ControlHost::new(
            FakeWindowHost::new(Vec::new()),
            ControlConfig {
                mode: ExecMode::Step,
                ..ControlConfig::default()
            },
        );
        let pixels = vec![0x22u8; 4 * 4 * 4];
        for flip in 0..3u64 {
            host.present(&Frame {
                width: 4,
                height: 4,
                pitch: 16,
                pixels: &pixels,
            });
            host.observe_flip(&FlipMeta {
                flip,
                clock_nanos: (flip + 1) * 16_000_000,
                cursor: (flip + 1) * 100,
                instructions_passed: 0,
                pointer_shown: true,
                pointer_pos: (0, 0),
                route_active: true,
                route_remaining: (3 - flip) as usize,
            });
        }
        assert!(
            host.inner().pauses.is_empty(),
            "route pre-roll must never pause"
        );
    }

    /// Build a tiny multi-flip stub program (presents `count` frames, writing a
    /// distinct pixel on flips `0..5` and settling on flips `5..count`, then
    /// exiting with `eax == count`).
    fn multi_flip_stub(count: u32) -> Vec<u8> {
        // 0x400000: mov ecx, count       ; b9 <count>           (5 bytes, 0..5)
        // 0x400005: mov eax, 0           ; b8 00 00 00 00       (5 bytes, 5..10)
        // loop (0x40000a):
        //   cmp eax, 5                   ; 83 f8 05             (3 bytes, 10..13)
        //   jge skip                     ; 7d 05                (2 bytes, 13..15)
        //   mov [0x100000], eax          ; a3 00 00 10 00       (5 bytes, 15..20)
        // skip (0x400014):
        //   int 0x20                     ; cd 20                (2 bytes, 20..22)
        //   inc eax                      ; 40                   (1 byte,  22..23)
        //   dec ecx                      ; 49                   (1 byte,  23..24)
        //   jnz loop                     ; 75 f0 (-16 -> 10)    (2 bytes, 24..26)
        //   int 0x21                     ; cd 21                (2 bytes, 26..28)
        let mut code = Vec::new();
        code.push(0xb9);
        code.extend_from_slice(&count.to_le_bytes());
        code.extend_from_slice(&[0xb8, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x83, 0xf8, 0x05]);
        code.extend_from_slice(&[0x7d, 0x05]);
        code.extend_from_slice(&[0xa3, 0x00, 0x00, 0x10, 0x00]);
        code.extend_from_slice(&[0xcd, stub::INT_PRESENT]);
        code.push(0x40);
        code.push(0x49);
        code.extend_from_slice(&[0x75, (-16i8) as u8]);
        code.extend_from_slice(&[0xcd, stub::INT_EXIT]);
        code
    }

    #[test]
    fn deterministic_equivalence_control_host_recording_replays_bit_exact_on_headless() {
        // 1. Drive a multi-flip stub guest via ControlHost<Headless> + ControlBus
        //    exercising move, click, key_hold, chord, wait, wait_until_change,
        //    wait_until_settled, pause/resume, and pipe_route.
        let mut control = ControlHost::new(
            Headless::new(),
            ControlConfig {
                mode: ExecMode::Step,
                owner: InputOwner::Agent,
                ..ControlConfig::default()
            },
        );
        let bus = control.bus();

        let driver_bus = bus.clone();
        let driver = std::thread::spawn(move || {
            let st = driver_bus.wait_until_paused(Some(Duration::from_secs(5)));
            assert!(st.paused);
            assert_eq!(st.flip, Some(0));

            // Move + click on flip 0..3 (move @ 0, settle @ 1 down, up @ 2).
            let r = driver_bus.dispatch_sync(
                Command::Act {
                    action: Action::Click {
                        x: Some(120),
                        y: Some(80),
                        button: Button::Left,
                        hold_flips: 1,
                        hold_ms: None,
                        settle_flips: 1,
                    },
                    auto_step: true,
                },
                Some(Duration::from_secs(5)),
            );
            assert!(r.ok);
            assert_eq!(r.status.flip, Some(3));

            // Wait until change (flip 3->4 mutates pixel 0).
            let r = driver_bus.dispatch_sync(
                Command::WaitUntilChange {
                    max_flips: 5,
                    min_diff_pct: 1.0,
                },
                Some(Duration::from_secs(5)),
            );
            assert!(r.ok);
            assert!(matches!(
                r.data,
                crate::control::bus::ResponseData::WaitResult(WaitResult {
                    satisfied: true,
                    flips_elapsed: 1,
                    ..
                })
            ));

            // Chord + key hold via batch.
            let r = driver_bus.dispatch_sync(
                Command::Batch {
                    actions: vec![
                        Action::Chord {
                            keys: vec!["LeftShift".into(), "A".into()],
                            hold_flips: 1,
                            hold_ms: None,
                            lead_flips: 1,
                        },
                        Action::KeyHold {
                            key: "Space".into(),
                            hold_flips: 2,
                            hold_ms: None,
                        },
                    ],
                    auto_step: true,
                },
                Some(Duration::from_secs(5)),
            );
            assert!(r.ok);

            // Pipe a relative #lego-legacy-route 1 snippet.
            let r = driver_bus.dispatch_sync(
                Command::PipeRoute {
                    route_text: "#lego-legacy-route 1\nflip 0 move 10 15\nflip 1 down right\nflip 2 up right\n".into(),
                    relative: true,
                    auto_step: true,
                },
                Some(Duration::from_secs(5)),
            );
            assert!(r.ok);

            // Fixed wait (2 flips).
            let r = driver_bus.dispatch_sync(
                Command::Wait {
                    flips: Some(2),
                    ms: None,
                },
                Some(Duration::from_secs(5)),
            );
            assert!(r.ok);

            // Wait until settled (flips >= 5 stop changing pixels).
            let r = driver_bus.dispatch_sync(
                Command::WaitUntilSettled {
                    max_flips: 10,
                    stable_flips: 2,
                    max_diff_pct: 0.0,
                },
                Some(Duration::from_secs(5)),
            );
            assert!(r.ok);
            assert!(matches!(
                r.data,
                crate::control::bus::ResponseData::WaitResult(WaitResult {
                    satisfied: true,
                    ..
                })
            ));

            // Pause then resume to finish remaining flips.
            assert!(driver_bus.dispatch(Command::Pause).ok);
            assert!(driver_bus.dispatch(Command::Resume).ok);
        });

        let mut machine = Machine::new(&Title::STUB, &mut control).expect("machine");
        machine.load_stub().expect("stub");
        machine
            .arena
            .write(stub::ENTRY, &multi_flip_stub(20))
            .expect("multi-flip stub");
        machine.recording = Some(Route::new());

        let mut log = RunLog::create("control-eq-live", crate::cli::Trace::Off).expect("log");
        let live_finish = machine.run(&mut control, &mut log, 100_000);
        let live_digest = machine.state_digest();
        control.mark_finished(&live_finish, &live_digest);
        driver.join().unwrap();

        assert_eq!(
            live_finish.outcome,
            crate::machine::Outcome::Exited { code: 20 }
        );
        assert_eq!(live_finish.flips, 20);

        let recorded_text = machine
            .recording
            .as_ref()
            .expect("recording enabled")
            .to_text();
        let recorded_route = Route::parse(&recorded_text).expect("valid recorded route");
        assert!(
            recorded_route.len() >= 10,
            "recorded route captured all actions: {recorded_text}"
        );

        // 2. Replay the exact recorded route on a bare Headless host.
        let mut replay_host = Headless::new();
        let mut replay_machine = Machine::new(&Title::STUB, &mut replay_host).expect("machine");
        replay_machine.load_stub().expect("stub");
        replay_machine
            .arena
            .write(stub::ENTRY, &multi_flip_stub(20))
            .expect("multi-flip stub");
        replay_machine.route = Some(recorded_route);

        let mut replay_log =
            RunLog::create("control-eq-replay", crate::cli::Trace::Off).expect("log");
        let replay_finish = replay_machine.run(&mut replay_host, &mut replay_log, 100_000);
        let replay_digest = replay_machine.state_digest();

        // 3. Assert bit-exact equivalence across all four determinism observables.
        assert_eq!(live_finish.outcome, replay_finish.outcome);
        assert_eq!(live_finish.cursor, replay_finish.cursor);
        assert_eq!(live_finish.flips, replay_finish.flips);
        assert_eq!(live_finish.declared_millis, replay_finish.declared_millis);
        assert_eq!(live_digest, replay_digest);

        // 4. Also verify real `--stub` through `run_digested` with ControlHost.
        let base_cli = Cli {
            stub: true,
            ..Cli::default()
        };
        let baseline = crate::testkit::run_headless(&Title::STUB, &base_cli, 100_000);
        let mut stub_control = ControlHost::new(
            Headless::new(),
            ControlConfig {
                mode: ExecMode::Live,
                ..ControlConfig::default()
            },
        );
        let (ctrl_finish, _, ctrl_digest) =
            crate::run::run_digested(&Title::STUB, &base_cli, &mut stub_control, 100_000)
                .expect("run stub under ControlHost");
        assert_eq!(baseline.finish, ctrl_finish);
        assert_eq!(baseline.digest, ctrl_digest);
    }

    #[test]
    fn static_menu_click_poll_releases_via_pace_declared_ms_without_new_flip() {
        let mut host = ControlHost::new(
            FakeWindowHost::new(Vec::new()),
            ControlConfig {
                mode: ExecMode::Live,
                owner: InputOwner::Agent,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();

        let pixels = vec![0x33u8; 4 * 4 * 4];
        host.present(&Frame {
            width: 4,
            height: 4,
            pitch: 16,
            pixels: &pixels,
        });
        host.pace(1_000_000_000); // 1000 ms
        host.observe_flip(&FlipMeta {
            flip: 10,
            clock_nanos: 1_000_000_000,
            cursor: 500,
            instructions_passed: 0,
            pointer_shown: true,
            pointer_pos: (0, 0),
            route_active: false,
            route_remaining: 0,
        });

        assert!(
            bus.dispatch(Command::Act {
                action: Action::ClickPoll {
                    x: Some(320),
                    y: Some(240),
                    button: Button::Left,
                    hold_flips: 5,
                    hold_ms: 150,
                },
                auto_step: false,
            })
            .ok
        );

        // Flip 10 boundary: Move + Down fire.
        assert_eq!(
            host.poll_input(10),
            [Input::Move { x: 320, y: 240 }, Input::Down(Button::Left),]
        );
        // Guest enters static menu loop (no new flip!): poll_slow advances pace
        // by 100 ms declared time and calls poll_input(10) again.
        host.pace(1_100_000_000);
        assert_eq!(host.poll_input(10), []);
        // Second 100 ms poll reaches 1200 ms >= 1000 + 150 ms -> Up fires!
        host.pace(1_200_000_000);
        assert_eq!(host.poll_input(10), [Input::Up(Button::Left)]);
    }

    #[test]
    fn pace_scales_live_declared_time_and_avoids_sleep_jump_after_uncapped_burst() {
        struct PaceProbe {
            inner: Headless,
            seen_nanos: Vec<u64>,
        }
        impl Host for PaceProbe {
            fn present(&mut self, frame: &Frame<'_>) {
                self.inner.present(frame);
            }
            fn poll_input(&mut self, flip: u64) -> Vec<Input> {
                self.inner.poll_input(flip)
            }
            fn audio(&mut self, samples: &[i16]) {
                self.inner.audio(samples);
            }
            fn map(&mut self, len: usize) -> Result<Mapping, HostError> {
                self.inner.map(len)
            }
            fn pace(&mut self, declared_nanos: u64) -> f64 {
                self.seen_nanos.push(declared_nanos);
                1.0
            }
            fn is_paced(&self) -> bool {
                true
            }
        }

        let mut host = ControlHost::new(
            PaceProbe {
                inner: Headless::new(),
                seen_nanos: Vec::new(),
            },
            ControlConfig {
                mode: ExecMode::Step,
                step_uncapped: true,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();

        // Uncapped burst in Step mode skips inner.pace completely.
        host.pace(10_000_000_000);
        assert!(host.inner().seen_nanos.is_empty());

        // Switch to Live 2.0x pace: +2s declared maps to +1s scaled, starting from 0 (no 10s jump).
        assert!(
            bus.dispatch(Command::SetMode {
                mode: ExecMode::Live,
                step_uncapped: None,
                pace_route: None,
            })
            .ok
        );
        assert!(bus.dispatch(Command::SetPace(2.0)).ok);
        host.pace(10_000_000_000);
        host.pace(12_000_000_000);
        assert_eq!(host.inner().seen_nanos, [0, 1_000_000_000]);

        // Switch to 0.5x slow-mo: +1s declared maps to +2s scaled -> 3s total.
        assert!(bus.dispatch(Command::SetPace(0.5)).ok);
        host.pace(13_000_000_000);
        assert_eq!(host.inner().seen_nanos, [0, 1_000_000_000, 3_000_000_000]);
    }

    #[test]
    fn control_host_applies_relative_steered_scaling_hint_and_escape_guard() {
        use crate::title::{MouseMode, TitleGuide};

        const STEERED_TITLE: Title = Title {
            name: "Steered Test",
            guide: TitleGuide {
                resolution: (640, 480),
                mouse_mode: MouseMode::RelativeSteered {
                    virtual_span: (1280, 1280),
                    recenter: (320, 240),
                    start_corner: (0, 480),
                },
                ..TitleGuide::EMPTY
            },
            ..Title::STUB
        };

        let mut host = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title: &STEERED_TITLE,
                mode: ExecMode::Live,
                owner: InputOwner::Agent,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();
        assert_eq!(bus.title().name, "Steered Test");
        assert_eq!(bus.status().pointer_pos, (0, 479));
        assert_eq!(bus.status().hw_pointer_pos, (320, 240));
        assert!(!bus.status().pointer_shown);

        // Even with default pointer_speed (1.0, 1.0) on ControlConfig, MouseMode::RelativeSteered
        // auto-scales dx by 1280/640 = 2.0 and dy by 1280/480 = 8/3 around recenter (320, 240).
        assert!(
            bus.dispatch(Command::Act {
                action: Action::MouseDelta {
                    dx: 30.0,
                    dy: -15.0,
                    flips: 1,
                    scale_x: None,
                    scale_y: None,
                },
                auto_step: false,
            })
            .ok
        );
        assert_eq!(host.poll_input(0), [Input::Move { x: 380, y: 200 }]);

        // Explicit scale override still wins over the RelativeSteered hint.
        host.put_pointer(320, 240);
        assert!(
            bus.dispatch(Command::Act {
                action: Action::MouseDelta {
                    dx: 10.0,
                    dy: 10.0,
                    flips: 1,
                    scale_x: Some(1.0),
                    scale_y: Some(1.0),
                },
                auto_step: false,
            })
            .ok
        );
        assert_eq!(host.poll_input(1), [Input::Move { x: 330, y: 250 }]);
    }

    #[test]
    fn headless_live_mode_enforces_wall_pace_while_step_and_route_stay_uncapped() {
        const MS: u64 = 1_000_000;

        let mut host = ControlHost::new(
            Headless::new(),
            ControlConfig {
                mode: ExecMode::Live,
                pace: 1.0,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();

        // 1. Live 1.0x: first flip anchors at 0 ms wait; next 4 flips of 20 ms
        //    declared time (80 ms total) should pace against ~80 ms wall time.
        let t0 = std::time::Instant::now();
        for i in 0..=4u64 {
            assert_eq!(host.pace(i * 20 * MS), 1.0);
        }
        let elapsed_1x = t0.elapsed();
        assert!(
            elapsed_1x >= Duration::from_millis(65),
            "expected ~80 ms wall time at 1.0x, got {elapsed_1x:?}"
        );

        // 2. Live 2.0x: 4 flips of 20 ms declared (80 ms declared) -> ~40 ms wall.
        assert!(bus.dispatch(Command::SetPace(2.0)).ok);
        // Transition flip re-anchors cleanly with zero stall.
        host.pace(100 * MS);
        let t1 = std::time::Instant::now();
        for i in 1..=4u64 {
            assert_eq!(host.pace((100 + i * 20) * MS), 1.0);
        }
        let elapsed_2x = t1.elapsed();
        assert!(
            elapsed_2x >= Duration::from_millis(30) && elapsed_2x < Duration::from_millis(120),
            "expected ~40 ms wall time at 2.0x, got {elapsed_2x:?}"
        );

        // 3. Step mode (step_uncapped: true) stays 100% uncapped even over 5 s declared.
        assert!(
            bus.dispatch(Command::SetMode {
                mode: ExecMode::Step,
                step_uncapped: Some(true),
                pace_route: None,
            })
            .ok
        );
        let t2 = std::time::Instant::now();
        for i in 1..=10u64 {
            assert_eq!(host.pace((200 + i * 500) * MS), 1.0);
        }
        assert!(
            t2.elapsed() < Duration::from_millis(25),
            "Step uncapped mode must not sleep"
        );

        // 4. Route pre-roll in Live mode stays 100% uncapped.
        assert!(
            bus.dispatch(Command::SetMode {
                mode: ExecMode::Live,
                step_uncapped: None,
                pace_route: None,
            })
            .ok
        );
        host.observe_flip(&FlipMeta {
            flip: 1,
            clock_nanos: 5_200 * MS,
            cursor: 100,
            instructions_passed: 0,
            pointer_shown: true,
            pointer_pos: (0, 0),
            route_active: true,
            route_remaining: 5,
        });
        let t3 = std::time::Instant::now();
        for i in 1..=10u64 {
            assert_eq!(host.pace((5_200 + i * 500) * MS), 1.0);
        }
        assert!(
            t3.elapsed() < Duration::from_millis(25),
            "active route replay must stay uncapped"
        );
    }

    #[test]
    fn headless_live_pace_resets_wall_anchor_across_pause_rewind_mode_and_pace_changes() {
        const MS: u64 = 1_000_000;
        const SEC: u64 = 1_000_000_000;

        let mut host = ControlHost::new(
            Headless::new(),
            ControlConfig {
                mode: ExecMode::Live,
                pace: 1.0,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();
        host.wall_pace.simulated = Some(0);

        // Initial flip anchors without sleeping even when starting at declared = 1 s.
        assert_eq!(host.pace(SEC), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 0);

        // +100 ms declared at 1.0x advances simulated wall clock by 100 ms.
        assert_eq!(host.pace(SEC + 100 * MS), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 100 * MS);

        // Pause for 15 s wall time, then resume: anchor resets, zero catch-up burst.
        host.set_paused(true);
        *host.wall_pace.simulated.as_mut().unwrap() += 15 * SEC;
        host.set_paused(false);
        assert_eq!(host.pace(SEC + 200 * MS), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 100 * MS);
        assert_eq!(host.pace(SEC + 300 * MS), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 200 * MS);

        // Switch to 0.5x slow-mo: transition flip re-anchors, next +100 ms takes 200 ms.
        assert!(bus.dispatch(Command::SetPace(0.5)).ok);
        assert_eq!(host.pace(SEC + 400 * MS), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 200 * MS);
        assert_eq!(host.pace(SEC + 500 * MS), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 400 * MS);

        // Switch to 2.0x fast-forward: transition flip re-anchors, next +100 ms takes 50 ms.
        assert!(bus.dispatch(Command::SetPace(2.0)).ok);
        assert_eq!(host.pace(SEC + 600 * MS), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 400 * MS);
        assert_eq!(host.pace(SEC + 700 * MS), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 450 * MS);

        // Rewind resets anchor cleanly with no sleep jump.
        host.reset_for_rewind();
        assert_eq!(host.pace(500 * MS), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 450 * MS);
        assert_eq!(host.pace(600 * MS), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 500 * MS);

        // Mode change Step (uncapped) -> Live resets anchor cleanly with no sleep jump.
        assert!(
            bus.dispatch(Command::SetMode {
                mode: ExecMode::Step,
                step_uncapped: Some(true),
                pace_route: None,
            })
            .ok
        );
        assert_eq!(host.pace(20 * SEC), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 500 * MS);
        assert!(
            bus.dispatch(Command::SetMode {
                mode: ExecMode::Live,
                step_uncapped: None,
                pace_route: None,
            })
            .ok
        );
        assert_eq!(host.pace(20 * SEC + 100 * MS), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 500 * MS);
        assert_eq!(host.pace(20 * SEC + 200 * MS), 1.0);
        assert_eq!(host.wall_pace.wall_nanos(), 550 * MS);
    }

    #[test]
    fn live_pace_sleep_does_not_inflate_over_budget_flips() {
        const MS: u64 = 1_000_000;

        const TITLE_20HZ: Title = Title {
            flip_cost: crate::clock::FlipCost::Refresh(20),
            ..Title::STUB
        };
        let mut host = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title: &TITLE_20HZ,
                mode: ExecMode::Live,
                pace: 0.5,
                ..ControlConfig::default()
            },
        );
        let pixels = vec![0x33u8; 4 * 4 * 4];
        let frame = Frame {
            width: 4,
            height: 4,
            pitch: 16,
            pixels: &pixels,
        };

        // 3 flips of 50 ms declared each at 0.5x live pace: intentional pacing
        // sleeps ~100 ms per flip (> 50 ms declared budget) while actual compute
        // is sub-millisecond. None of these flips are over compute budget.
        for f in 0..3u64 {
            let clock = (f + 1) * 50 * MS;
            host.pace(clock);
            host.present(&frame);
            host.observe_flip(&FlipMeta {
                flip: f,
                clock_nanos: clock,
                cursor: (f + 1) * 1000,
                instructions_passed: 0,
                pointer_shown: true,
                pointer_pos: (0, 0),
                route_active: false,
                route_remaining: 0,
            });
        }

        let m = host.telemetry_report(None).full;
        assert_eq!(m.flips, 3);
        assert!(
            host.pace_sleep_nanos() >= 150 * MS,
            "expected >=150 ms intentional pace sleep, got {} ms",
            host.pace_sleep_nanos() / MS
        );
        assert!(
            m.wall_nanos >= 150 * MS,
            "wall_nanos must still include pacing sleep (got {} ms)",
            m.wall_nanos / MS
        );
        assert_eq!(
            m.over_budget_flips, 0,
            "intentional pace sleep must not count as over-budget compute (got {} / {}, pct={:.1}%)",
            m.over_budget_flips, m.flips, m.over_budget_pct
        );
        assert_eq!(m.over_budget_pct, 0.0);
    }

    #[test]
    fn cursor_contracts_init_center_shared_sync_and_relative_steered_not_pinned() {
        use crate::title::{MouseMode, TitleGuide};

        // 1. AbsoluteKept initializes at (320, 240), syncs Shared human moves
        //    into timeline, and reconciles observe_flip when pointer_shown == true.
        let mut abs = ControlHost::new(
            FakeWindowHost::new(vec![Input::Move { x: 150, y: 120 }]),
            ControlConfig {
                mode: ExecMode::Live,
                owner: InputOwner::Shared,
                ..ControlConfig::default()
            },
        );
        let abs_bus = abs.bus();
        assert_eq!(abs_bus.status().pointer_pos, (320, 240));
        let _ = abs.poll_input(0);
        assert_eq!(abs_bus.status().pointer_pos, (150, 120));
        // A relative MouseDelta after a human move in Shared mode must start from (150, 120).
        assert!(
            abs_bus
                .dispatch(Command::Act {
                    action: Action::MouseDelta {
                        dx: 10.0,
                        dy: -5.0,
                        flips: 1,
                        scale_x: Some(1.0),
                        scale_y: Some(1.0),
                    },
                    auto_step: false,
                })
                .ok
        );
        assert_eq!(abs.poll_input(1), [Input::Move { x: 160, y: 115 }]);
        // observe_flip reconciles meta.pointer_pos when pointer_shown == true.
        abs.observe_flip(&FlipMeta {
            flip: 2,
            clock_nanos: 32_000_000,
            cursor: 200,
            instructions_passed: 0,
            pointer_shown: true,
            pointer_pos: (400, 300),
            route_active: false,
            route_remaining: 0,
        });
        assert_eq!(abs_bus.status().pointer_pos, (400, 300));

        // 2. RelativeSteered starts visual cursor at clamped start_corner (0, 479),
        //    integrates emitted deltas / scale, and is NOT pinned by per-flip put_pointer(320, 240).
        const STEERED_TITLE: Title = Title {
            name: "Steered Contract",
            guide: TitleGuide {
                resolution: (640, 480),
                mouse_mode: MouseMode::RelativeSteered {
                    virtual_span: (1280, 1280),
                    recenter: (320, 240),
                    start_corner: (0, 480),
                },
                ..TitleGuide::EMPTY
            },
            ..Title::STUB
        };
        let mut rel = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title: &STEERED_TITLE,
                mode: ExecMode::Live,
                owner: InputOwner::Agent,
                ..ControlConfig::default()
            },
        );
        let rel_bus = rel.bus();
        assert_eq!(rel_bus.status().pointer_pos, (0, 479));
        assert!(
            rel_bus
                .dispatch(Command::Act {
                    action: Action::MouseDelta {
                        dx: 30.0,
                        dy: -15.0,
                        flips: 1,
                        scale_x: None,
                        scale_y: None,
                    },
                    auto_step: false,
                })
                .ok
        );
        assert_eq!(rel.poll_input(0), [Input::Move { x: 380, y: 200 }]);
        assert_eq!(rel_bus.status().pointer_pos, (30, 464));
        // Per-flip SetCursorPos(320, 240) resets hw anchor ONLY, never visual cursor.
        rel.put_pointer(320, 240);
        assert_eq!(rel_bus.status().pointer_pos, (30, 464));
        assert_eq!(rel_bus.status().hw_pointer_pos, (320, 240));
    }

    #[test]
    fn synthetic_four_cursor_contracts_match_rendered_centroid_and_crosshair() {
        use crate::control::observe::{render_frame_png, ObserveOptions};
        use crate::title::{MouseMode, TitleGuide};

        const W: u32 = 640;
        const H: u32 = 480;

        // --- Contract 1: SoftwareAbsolute (e.g. poll-release UI title) ---
        const SOFT_ABS_TITLE: Title = Title {
            name: "SoftwareAbsolute Stub",
            guide: TitleGuide {
                resolution: (W, H),
                mouse_mode: MouseMode::SoftwareAbsolute {
                    requires_poll_release: true,
                },
                ..TitleGuide::EMPTY
            },
            ..Title::STUB
        };
        let mut sa = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title: &SOFT_ABS_TITLE,
                mode: ExecMode::Live,
                ..ControlConfig::default()
            },
        );
        assert_eq!(sa.bus().status().pointer_pos, (320, 240));
        assert!(!sa.bus().status().pointer_shown);
        assert!(
            sa.bus()
                .dispatch(Command::Act {
                    action: Action::ClickPoll {
                        x: Some(210),
                        y: Some(140),
                        button: Button::Left,
                        hold_flips: 3,
                        hold_ms: 150,
                    },
                    auto_step: false,
                })
                .ok
        );
        assert_eq!(
            sa.poll_input(0),
            [Input::Move { x: 210, y: 140 }, Input::Down(Button::Left)]
        );
        sa.pace(200_000_000);
        assert_eq!(sa.poll_input(0), [Input::Up(Button::Left)]);
        assert_eq!(sa.bus().status().pointer_pos, (210, 140));
        // SoftwareAbsolute reconciles meta.pointer_pos during route replays even while !pointer_shown.
        sa.observe_flip(&FlipMeta {
            flip: 1,
            clock_nanos: 216_000_000,
            cursor: 100,
            instructions_passed: 0,
            pointer_shown: false,
            pointer_pos: (420, 310),
            route_active: true,
            route_remaining: 1,
        });
        assert_eq!(sa.bus().status().pointer_pos, (420, 310));

        // --- Contract 2: SoftwareRelative (transition SetCursorPos(320,240) must NOT desync) ---
        const SOFT_REL_TITLE: Title = Title {
            name: "SoftwareRelative Stub",
            guide: TitleGuide {
                resolution: (W, H),
                mouse_mode: MouseMode::SoftwareRelative {
                    virtual_span: (W, H),
                    start_pos: (320, 240),
                },
                ..TitleGuide::EMPTY
            },
            ..Title::STUB
        };
        let mut sr = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title: &SOFT_REL_TITLE,
                mode: ExecMode::Live,
                ..ControlConfig::default()
            },
        );
        let sr_bus = sr.bus();
        let mut guest_hw = (320i32, 240i32);
        let mut guest_cur = (320i32, 240i32);
        let present_sr =
            |host: &mut ControlHost<Headless>, flip: u64, cur: (i32, i32), hw: (i32, i32)| {
                let pixels = render_3x3_cursor_bgra(W, H, cur.0, cur.1);
                host.present(&Frame {
                    width: W,
                    height: H,
                    pitch: W * 4,
                    pixels: &pixels,
                });
                host.observe_flip(&FlipMeta {
                    flip,
                    clock_nanos: flip * 16_000_000,
                    cursor: flip * 100,
                    instructions_passed: 0,
                    pointer_shown: false,
                    pointer_pos: hw,
                    route_active: false,
                    route_remaining: 0,
                });
            };
        let step_sr = |host: &mut ControlHost<Headless>,
                       flip: u64,
                       hw: &mut (i32, i32),
                       cur: &mut (i32, i32)| {
            for ev in host.poll_input(flip) {
                if let Input::Move { x, y } = ev {
                    let dx = x - hw.0;
                    let dy = y - hw.1;
                    *hw = (x, y);
                    cur.0 = (cur.0 + dx).clamp(0, W as i32 - 1);
                    cur.1 = (cur.1 + dy).clamp(0, H as i32 - 1);
                }
            }
        };

        // Move to (585, 430).
        assert!(
            sr_bus
                .dispatch(Command::Act {
                    action: Action::Move {
                        x: 585,
                        y: 430,
                        glide_flips: 1,
                    },
                    auto_step: false,
                })
                .ok
        );
        step_sr(&mut sr, 0, &mut guest_hw, &mut guest_cur);
        assert_eq!(guest_cur, (585, 430));
        // Mode transition calls SetCursorPos(320, 240) while rendered cursor stays at (585, 430)!
        guest_hw = (320, 240);
        sr.put_pointer(320, 240);
        present_sr(&mut sr, 1, guest_cur, guest_hw);
        assert_eq!(sr_bus.status().pointer_pos, (585, 430));
        assert_eq!(sr_bus.status().hw_pointer_pos, (320, 240));

        // Post-transition move to (270, 100) needs dy=-330 from hw.y=240 (unclamped ny=-90).
        assert!(
            sr_bus
                .dispatch(Command::Act {
                    action: Action::Move {
                        x: 270,
                        y: 100,
                        glide_flips: 1,
                    },
                    auto_step: false,
                })
                .ok
        );
        step_sr(&mut sr, 1, &mut guest_hw, &mut guest_cur);
        present_sr(&mut sr, 2, guest_cur, guest_hw);
        let snap = sr_bus.latest_frame().unwrap();
        let centroid = find_green_cursor_centroid(&snap.bgra, W, H);
        let png = render_frame_png(
            &snap,
            ObserveOptions {
                cursor: true,
                ..ObserveOptions::default()
            },
            snap.pointer_pos,
        )
        .unwrap();
        let cross = png_crosshair_red_center(&png);
        assert_eq!(centroid, (270, 100));
        assert_eq!(sr_bus.status().pointer_pos, (270, 100));
        assert_eq!(snap.pointer_pos, (270, 100));
        assert_eq!(cross, (270, 100));

        // --- Contract 3: RelativeSteered (per-flip recenter + owed-delta chunking + Move/Click/Drag) ---
        const REL_STEER_TITLE: Title = Title {
            name: "RelativeSteered Stub",
            guide: TitleGuide {
                resolution: (W, H),
                mouse_mode: MouseMode::RelativeSteered {
                    virtual_span: (1280, 1280),
                    recenter: (320, 240),
                    start_corner: (0, 480),
                },
                ..TitleGuide::EMPTY
            },
            ..Title::STUB
        };
        let mut rs = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title: &REL_STEER_TITLE,
                mode: ExecMode::Live,
                ..ControlConfig::default()
            },
        );
        let rs_bus = rs.bus();
        assert_eq!(rs_bus.status().pointer_pos, (0, 479));
        let mut rs_hw = (320i32, 240i32);
        let mut rs_cur = (0.0f64, 479.0f64);
        let (sx, sy) = (2.0f64, 1280.0 / 480.0);
        let mut rs_flip = 0u64;
        let run_rs_flip = |host: &mut ControlHost<Headless>,
                           flip: &mut u64,
                           hw: &mut (i32, i32),
                           cur: &mut (f64, f64)| {
            // Guest calls SetCursorPos(320, 240) EVERY flip.
            *hw = (320, 240);
            host.put_pointer(320, 240);
            let pixels = render_3x3_cursor_bgra(W, H, cur.0.round() as i32, cur.1.round() as i32);
            host.present(&Frame {
                width: W,
                height: H,
                pitch: W * 4,
                pixels: &pixels,
            });
            host.observe_flip(&FlipMeta {
                flip: *flip,
                clock_nanos: *flip * 33_000_000,
                cursor: *flip * 100,
                instructions_passed: 0,
                pointer_shown: false,
                pointer_pos: *hw,
                route_active: false,
                route_remaining: 0,
            });
            for ev in host.poll_input(*flip) {
                if let Input::Move { x, y } = ev {
                    assert!((0..W as i32).contains(&x) && (0..H as i32).contains(&y));
                    let dx = x - hw.0;
                    let dy = y - hw.1;
                    *hw = (x, y);
                    cur.0 = (cur.0 + f64::from(dx) / sx).clamp(0.0, f64::from(W - 1));
                    cur.1 = (cur.1 + f64::from(dy) / sy).clamp(0.0, f64::from(H - 1));
                }
            }
            *flip += 1;
        };

        // Large single-flip MouseDelta(+300, 0) chunks across 2 recenter flips.
        let r = rs_bus.dispatch(Command::Act {
            action: Action::MouseDelta {
                dx: 300.0,
                dy: 0.0,
                flips: 1,
                scale_x: None,
                scale_y: None,
            },
            auto_step: false,
        });
        assert!(r.ok);
        for _ in 0..3 {
            run_rs_flip(&mut rs, &mut rs_flip, &mut rs_hw, &mut rs_cur);
        }
        assert!((rs_cur.0 - 300.0).abs() <= 1.0);
        assert_eq!(rs_bus.status().pointer_pos, (300, 479));

        // Absolute Action::Move(480, 120) + Action::Drag(480, 120 -> 140, 340).
        assert!(
            rs_bus
                .dispatch(Command::Act {
                    action: Action::Move {
                        x: 480,
                        y: 120,
                        glide_flips: 1,
                    },
                    auto_step: false,
                })
                .ok
        );
        for _ in 0..6 {
            run_rs_flip(&mut rs, &mut rs_flip, &mut rs_hw, &mut rs_cur);
        }
        let snap = rs_bus.latest_frame().unwrap();
        let centroid = find_green_cursor_centroid(&snap.bgra, W, H);
        let png = render_frame_png(
            &snap,
            ObserveOptions {
                cursor: true,
                ..ObserveOptions::default()
            },
            snap.pointer_pos,
        )
        .unwrap();
        let cross = png_crosshair_red_center(&png);
        assert!((centroid.0 - 480).abs() <= 1 && (centroid.1 - 120).abs() <= 1);
        assert!((snap.pointer_pos.0 - centroid.0).abs() <= 1);
        assert!((snap.pointer_pos.1 - centroid.1).abs() <= 1);
        assert_eq!(cross, snap.pointer_pos);
        assert_eq!(rs_bus.status().pointer_pos, snap.pointer_pos);

        // Relative Drag translates both press position and drag leg cleanly.
        assert!(
            rs_bus
                .dispatch(Command::Act {
                    action: Action::Drag {
                        from_x: 480,
                        from_y: 120,
                        to_x: 140,
                        to_y: 340,
                        button: Button::Left,
                        step_px: 120,
                    },
                    auto_step: false,
                })
                .ok
        );
        for _ in 0..10 {
            run_rs_flip(&mut rs, &mut rs_flip, &mut rs_hw, &mut rs_cur);
        }
        assert!(
            (rs_bus.status().pointer_pos.0 - 140).abs() <= 1
                && (rs_bus.status().pointer_pos.1 - 340).abs() <= 1,
            "drag landed at {:?}",
            rs_bus.status().pointer_pos
        );
    }

    #[test]
    fn type_text_in_live_mode_after_poll_input_holds_first_char_across_flips() {
        use crate::control::timeline::DIK_LSHIFT;

        let mut host = ControlHost::new(
            Headless::new(),
            ControlConfig {
                mode: ExecMode::Live,
                owner: InputOwner::Agent,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();
        let meta = |flip: u64| FlipMeta {
            flip,
            clock_nanos: flip * 16_000_000,
            cursor: flip * 1000,
            instructions_passed: 0,
            pointer_shown: true,
            pointer_pos: (0, 0),
            route_active: false,
            route_remaining: 0,
        };
        let key = |code: u32, down: bool| Input::Key { code, down };
        let step = |host: &mut ControlHost<Headless>, flip: u64| {
            host.observe_flip(&meta(flip));
            host.poll_input(flip)
        };

        // Live mode: flip 554 already observed and polled; guest is mid-frame 555.
        assert_eq!(step(&mut host, 554), []);
        assert!(
            bus.dispatch(Command::Act {
                action: Action::TypeText {
                    text: "AGY".to_owned(),
                    flip_gap: 8,
                },
                auto_step: false,
            })
            .ok
        );

        let mut cursor = 555u64;
        for (down_flip, code) in [(555, 0x1e), (564, 0x22), (573, 0x15)] {
            while cursor < down_flip {
                assert_eq!(step(&mut host, cursor), [], "gap flip {cursor}");
                cursor += 1;
            }
            assert_eq!(
                step(&mut host, down_flip),
                [key(DIK_LSHIFT, true), key(code, true)]
            );
            assert_eq!(
                step(&mut host, down_flip + 1),
                [key(code, false), key(DIK_LSHIFT, false)]
            );
            cursor = down_flip + 2;
        }

        // Switching Human -> Agent mid-frame after poll_input(600) still holds across flips.
        assert!(bus.dispatch(Command::SetOwner(InputOwner::Human)).ok);
        assert_eq!(step(&mut host, 600), []);
        assert!(bus.dispatch(Command::SetOwner(InputOwner::Agent)).ok);
        assert!(
            bus.dispatch(Command::Act {
                action: Action::TypeText {
                    text: "a".to_owned(),
                    flip_gap: 2,
                },
                auto_step: false,
            })
            .ok
        );
        assert_eq!(step(&mut host, 601), [key(0x1e, true)]);
        assert_eq!(step(&mut host, 602), [key(0x1e, false)]);

        // Unpolled flip boundary (Step-mode pause at flip 700) delivers down on 700, up on 701.
        host.observe_flip(&meta(700));
        assert!(
            bus.dispatch(Command::Act {
                action: Action::TypeText {
                    text: "Z".to_owned(),
                    flip_gap: 2,
                },
                auto_step: false,
            })
            .ok
        );
        assert_eq!(
            host.poll_input(700),
            [key(DIK_LSHIFT, true), key(0x2c, true)]
        );
        assert_eq!(
            step(&mut host, 701),
            [key(0x2c, false), key(DIK_LSHIFT, false)]
        );

        // Live-mode mid-frame chord after poll_input(701) preserves 1-flip prefix lead/trail (#348).
        assert!(
            bus.dispatch(Command::Act {
                action: Action::Chord {
                    keys: vec!["F2".into(), "W".into()],
                    hold_flips: 1,
                    hold_ms: None,
                    lead_flips: 1,
                },
                auto_step: false,
            })
            .ok
        );
        assert_eq!(step(&mut host, 702), [key(0x3c, true)]);
        assert_eq!(step(&mut host, 703), [key(0x11, true)]);
        assert_eq!(step(&mut host, 704), [key(0x11, false)]);
        assert_eq!(step(&mut host, 705), [key(0x3c, false)]);
    }

    #[test]
    fn blank_cursor_shape_suppresses_crosshair_only_when_os_pointer_is_shown() {
        use crate::control::observe::{render_frame_png, ObserveOptions};
        use crate::title::{MouseMode, TitleGuide};

        const ABS_TITLE: Title = Title {
            name: "Blank Cursor Abs",
            guide: TitleGuide {
                resolution: (64, 48),
                mouse_mode: MouseMode::AbsoluteKept,
                ..TitleGuide::EMPTY
            },
            ..Title::STUB
        };
        let mut host = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title: &ABS_TITLE,
                mode: ExecMode::Live,
                owner: InputOwner::Agent,
                ..ControlConfig::default()
            },
        );
        let bus = host.bus();
        let bgra = vec![0x20u8; 64 * 48 * 4];
        let present = |host: &mut ControlHost<Headless>, flip: u64, shown: bool| {
            host.present(&Frame {
                width: 64,
                height: 48,
                pitch: 64 * 4,
                pixels: &bgra,
            });
            host.observe_flip(&FlipMeta {
                flip,
                clock_nanos: flip * 16_000_000,
                cursor: flip * 100,
                instructions_passed: 0,
                pointer_shown: shown,
                pointer_pos: (32, 24),
                route_active: false,
                route_remaining: 0,
            });
        };
        let opts = ObserveOptions {
            cursor: true,
            ..ObserveOptions::default()
        };

        // Visible arrow cursor -> crosshair drawn at (32, 24).
        let opaque = Cursor {
            width: 1,
            height: 1,
            hot: (0, 0),
            pixels: vec![255, 255, 255, 255],
        };
        assert!(!opaque.is_blank());
        assert!(Cursor::none().is_blank());
        host.pointer_shape(Some(&opaque));
        present(&mut host, 0, true);
        assert!(!bus.status().cursor_blank);
        let snap0 = bus.latest_frame().unwrap();
        let png0 = render_frame_png(&snap0, opts, snap0.pointer_pos).unwrap();
        assert_eq!(png_crosshair_red_center(&png0), (32, 24));

        // SetCursor(0) while OS cursor is shown -> crosshair suppressed (equals raw PNG).
        host.pointer_shape(Some(&Cursor::none()));
        present(&mut host, 1, true);
        assert!(bus.status().cursor_blank);
        let snap1 = bus.latest_frame().unwrap();
        assert!(snap1.cursor_blank);
        let raw1 = render_frame_png(&snap1, ObserveOptions::default(), snap1.pointer_pos).unwrap();
        let png1 = render_frame_png(&snap1, opts, snap1.pointer_pos).unwrap();
        assert_eq!(png1, raw1, "blank OS cursor suppresses --cursor");

        // Software-cursor title (!pointer_shown) keeps crosshair even if shape is blank.
        present(&mut host, 2, false);
        let snap2 = bus.latest_frame().unwrap();
        let png2 = render_frame_png(&snap2, opts, snap2.pointer_pos).unwrap();
        assert_eq!(png_crosshair_red_center(&png2), (32, 24));

        // Rewind resets cursor_blank and restores host default cursor shape.
        host.reset_for_rewind();
        assert!(!bus.status().cursor_blank);
        assert_eq!(
            host.inner().shapes.last().and_then(|(_, s)| s.as_ref()),
            None
        );

        // Restoring host default arrow (None) re-enables crosshair.
        host.pointer_shape(Some(&Cursor::none()));
        host.pointer_shape(None);
        present(&mut host, 3, true);
        assert!(!bus.status().cursor_blank);
        let snap3 = bus.latest_frame().unwrap();
        let png3 = render_frame_png(&snap3, opts, snap3.pointer_pos).unwrap();
        assert_eq!(png_crosshair_red_center(&png3), (32, 24));
    }

    #[test]
    fn mid_route_abort_releases_held_inputs_mirrors_cursor_and_allows_live_act(
    ) -> Result<(), String> {
        use crate::control::http::{dispatch_http, HttpContext, HttpRequest};
        use crate::control::json::parse_json;
        use crate::title::{MouseMode, TitleGuide};
        use std::collections::BTreeMap;

        let route_text = "\
#lego-legacy-route 1
flip 1 move 140 90
flip 1 key Up down
flip 1 down left
flip 2 move 200 120
flip 8 key Up up
flip 8 up left
";
        let route = Route::parse(route_text).map_err(|e| e.to_string())?;

        // 1. Run a 12-flip stub with pace_route=true and Step mode so we can inspect
        //    mid-route mirrored state at flip 2, abort atomically via POST /api/mode,
        //    and drive the remaining flips via POST /api/act.
        let mut control = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title: &Title::STUB,
                mode: ExecMode::Step,
                owner: InputOwner::Agent,
                pace_route: true,
                ..ControlConfig::default()
            },
        )
        .with_deferred_pause(true);
        let bus = control.bus();
        bus.set_machine_attached(true);

        let driver_bus = bus.clone();
        let driver = std::thread::spawn(move || -> Result<(), String> {
            let ctx = HttpContext::new(driver_bus.clone(), None);

            // Flip 0 pauses because pace_route=true + Step mode.
            let st0 = driver_bus.wait_until_paused(Some(Duration::from_secs(5)));
            if !st0.paused || st0.flip != Some(0) || !st0.route_active || !st0.pace_route {
                return Err(format!("unexpected flip 0 status: {st0:?}"));
            }

            // Step to flip 2 so flip 1's Move(140, 90), KeyDown(Up=0xc8), Down(Left)
            // have been delivered to the guest and mirrored into ControlBus.
            let step2 =
                driver_bus.dispatch_sync(Command::Step { flips: 2 }, Some(Duration::from_secs(5)));
            if !step2.ok || step2.status.flip != Some(2) {
                return Err(format!("step to flip 2 failed: {step2:?}"));
            }
            if !step2.status.route_active {
                return Err("expected route_active=true at flip 2".to_owned());
            }
            if step2.status.pointer_pos != (140, 90) {
                return Err(format!(
                    "expected mirrored pointer (140, 90), got {:?}",
                    step2.status.pointer_pos
                ));
            }
            if !step2.status.held_keys.contains(&0xc8) {
                return Err(format!(
                    "expected mirrored Up (0xc8) in held_keys, got {:?}",
                    step2.status.held_keys
                ));
            }
            if !driver_bus.held_buttons().contains(&Button::Left) {
                return Err(format!(
                    "expected mirrored Left button, got {:?}",
                    driver_bus.held_buttons()
                ));
            }

            // Verify GET /api/status exposes pace_route and route_active cleanly.
            let status_http = dispatch_http(
                &HttpRequest {
                    method: "GET".to_owned(),
                    path: "/api/status".to_owned(),
                    query: BTreeMap::new(),
                    headers: BTreeMap::new(),
                    body: Vec::new(),
                },
                &ctx,
            );
            let status_txt = std::str::from_utf8(&status_http.body).map_err(|e| e.to_string())?;
            let status_json = parse_json(status_txt)?;
            let status_obj = status_json
                .as_object()
                .ok_or_else(|| "status JSON not object".to_owned())?;
            if status_obj.get("pace_route").and_then(|v| v.as_bool()) != Some(true)
                || status_obj.get("route_active").and_then(|v| v.as_bool()) != Some(true)
            {
                return Err(format!("unexpected /api/status payload: {status_txt}"));
            }

            // Step 1 more flip to flip 3 so flip 2's Move(200, 120) is also mirrored.
            let step3 =
                driver_bus.dispatch_sync(Command::Step { flips: 1 }, Some(Duration::from_secs(5)));
            if !step3.ok || step3.status.flip != Some(3) {
                return Err(format!("step to flip 3 failed: {step3:?}"));
            }
            if step3.status.pointer_pos != (200, 120) {
                return Err(format!(
                    "expected mirrored pointer (200, 120), got {:?}",
                    step3.status.pointer_pos
                ));
            }

            // Abort mid-route while paused, staying in Step mode to verify immediate
            // release delivery on flip 3 and clean /api/act takeover on flip 4.
            let abort_http = dispatch_http(
                &HttpRequest {
                    method: "POST".to_owned(),
                    path: "/api/mode".to_owned(),
                    query: BTreeMap::new(),
                    headers: BTreeMap::new(),
                    body: br#"{"abort_route":true,"owner":"shared"}"#.to_vec(),
                },
                &ctx,
            );
            if abort_http.status != 200 {
                return Err(format!("abort_route failed: {}", abort_http.status));
            }
            let abort_txt = std::str::from_utf8(&abort_http.body).map_err(|e| e.to_string())?;
            let abort_json = parse_json(abort_txt)?;
            let abort_status = abort_json
                .as_object()
                .and_then(|o| o.get("status"))
                .and_then(|s| s.as_object())
                .ok_or_else(|| "missing status object in abort response".to_owned())?;
            if abort_status.get("route_active").and_then(|v| v.as_bool()) != Some(false) {
                return Err(format!(
                    "expected route_active=false immediately after abort: {abort_txt}"
                ));
            }

            // Advance 1 flip so flip 3's deliver_input delivers the synthetic releases
            // to the guest, then verify zero stuck keys/buttons in BusState.
            let after_abort =
                driver_bus.dispatch_sync(Command::Step { flips: 1 }, Some(Duration::from_secs(5)));
            if !after_abort.ok || after_abort.status.flip != Some(4) {
                return Err(format!("step after abort failed: {after_abort:?}"));
            }
            if !after_abort.status.held_keys.is_empty() || !driver_bus.held_buttons().is_empty() {
                return Err(format!(
                    "stuck inputs in BusState after abort: keys={:?} buttons={:?}",
                    after_abort.status.held_keys,
                    driver_bus.held_buttons()
                ));
            }

            // Send a live /api/act click and verify it drives the guest cleanly.
            let act_http = dispatch_http(
                &HttpRequest {
                    method: "POST".to_owned(),
                    path: "/api/act".to_owned(),
                    query: BTreeMap::new(),
                    headers: BTreeMap::new(),
                    body: br#"{"action":"click","x":333,"y":222,"button":"right","hold_flips":1,"settle_flips":1}"#
                        .to_vec(),
                },
                &ctx,
            );
            if act_http.status != 200 {
                return Err(format!("post-abort /api/act failed: {}", act_http.status));
            }
            let post_act = driver_bus.status();
            if post_act.pointer_pos != (333, 222) {
                return Err(format!(
                    "expected post-act pointer (333, 222), got {:?}",
                    post_act.pointer_pos
                ));
            }

            // Resume to completion.
            let _ = driver_bus.dispatch(Command::Resume);
            Ok(())
        });

        let mut machine = Machine::new(&Title::STUB, &mut control).map_err(|e| e.to_string())?;
        machine.load_stub().map_err(|e| e.to_string())?;
        machine
            .arena
            .write(stub::ENTRY, &multi_flip_stub(12))
            .map_err(|e| e.to_string())?;
        machine.route = Some(route);
        machine.recording = Some(Route::new());
        let obs_bus = bus.clone();
        machine.set_flip_observer(Box::new(move |m, h| {
            service_flip_boundary(&obs_bus, m, h);
        }));

        let mut log = RunLog::create("abort-route-test", crate::cli::Trace::Off)
            .map_err(|e| e.to_string())?;
        let finish = machine.run(&mut control, &mut log, 100_000);
        let digest = machine.state_digest();
        control.mark_finished(&finish, &digest);
        let _ = std::fs::remove_dir_all(log.dir());

        let join_res = driver
            .join()
            .map_err(|_| "driver thread panicked".to_owned())?;
        join_res?;

        assert_eq!(finish.flips, 12);
        assert!(!machine.route_active());
        assert!(
            machine.state.keys_down.is_empty(),
            "guest must have zero stuck keys after abort"
        );
        assert!(
            !machine.state.mouse_down && !machine.state.right_down,
            "guest must have zero stuck mouse buttons after abort"
        );
        // Guest must have received the synthetic Up(Left) and KeyUp(0xc8) at flip 3,
        // NOT the aborted flip 8 events, AND must have received the post-abort click at (333, 222).
        assert!(machine.input.iter().any(|((f, _), ev)| *f == 3
            && *ev
                == Input::Key {
                    code: 0xc8,
                    down: false
                }));
        assert!(machine
            .input
            .iter()
            .any(|((f, _), ev)| *f == 3 && *ev == Input::Up(Button::Left)));
        assert!(!machine.input.iter().any(|((f, _), _)| *f == 8));
        assert!(machine
            .input
            .iter()
            .any(|(_, ev)| *ev == Input::Move { x: 333, y: 222 }));
        assert!(machine
            .input
            .iter()
            .any(|(_, ev)| *ev == Input::Down(Button::Right)));
        assert!(machine
            .input
            .iter()
            .any(|(_, ev)| *ev == Input::Up(Button::Right)));

        // 2. Verify relative-steered CursorModel mirroring during route playback.
        const REL_TITLE: Title = Title {
            key: "rel-mirror",
            name: "Relative Mirror Stub",
            pointer_speed: (2.0, 2.0),
            guide: TitleGuide {
                resolution: (640, 480),
                mouse_mode: MouseMode::RelativeSteered {
                    virtual_span: (1280, 960),
                    recenter: (320, 240),
                    start_corner: (0, 480),
                },
                ..TitleGuide::EMPTY
            },
            ..Title::STUB
        };
        let mut rel_host = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title: &REL_TITLE,
                mode: ExecMode::Live,
                ..ControlConfig::default()
            },
        );
        let rel_bus = rel_host.bus();
        assert_eq!(rel_bus.status().pointer_pos, (0, 479));
        // Mirror a route move (+100 raw x, -40 raw y from recenter (320, 240)) -> (+50, -20) visual.
        rel_host.observe_route_inputs(&[Input::Move { x: 420, y: 200 }], 2);
        assert_eq!(rel_bus.status().pointer_pos, (50, 459));
        // Guest recenters pointer to (320, 240); visual cursor stays at (50, 459).
        rel_host.put_pointer(320, 240);
        assert_eq!(rel_bus.status().pointer_pos, (50, 459));
        // Next route move (+60 raw x, 0 raw y) -> (+30, 0) visual -> (80, 459), route finishes (0 left).
        rel_host.observe_route_inputs(&[Input::Move { x: 380, y: 240 }], 0);
        assert_eq!(rel_bus.status().pointer_pos, (80, 459));
        assert!(!rel_bus.status().route_active);
        Ok(())
    }

    #[test]
    fn paced_route_honors_pause_step_and_preserves_exact_state_digest() -> Result<(), String> {
        let route_text = "\
#lego-legacy-route 1
flip 1 move 100 50
flip 2 key Space down
flip 4 key Space up
flip 6 down left
flip 7 up left
";
        // Reference run on bare Headless.
        let mut ref_host = Headless::new();
        let mut ref_machine =
            Machine::new(&Title::STUB, &mut ref_host).map_err(|e| e.to_string())?;
        ref_machine.load_stub().map_err(|e| e.to_string())?;
        ref_machine
            .arena
            .write(stub::ENTRY, &multi_flip_stub(10))
            .map_err(|e| e.to_string())?;
        ref_machine.route = Some(Route::parse(route_text).map_err(|e| e.to_string())?);
        let mut ref_log =
            RunLog::create("paced-route-ref", crate::cli::Trace::Off).map_err(|e| e.to_string())?;
        let ref_finish = ref_machine.run(&mut ref_host, &mut ref_log, 100_000);
        let ref_digest = ref_machine.state_digest();
        let _ = std::fs::remove_dir_all(ref_log.dir());

        // Controlled run with pace_route = true + start_paused = true: pause on flip 0,
        // step 3 flips mid-route, then resume to finish. Must match digest bit-for-bit.
        let mut control = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title: &Title::STUB,
                mode: ExecMode::Live,
                owner: InputOwner::Agent,
                start_paused: true,
                pace_route: true,
                pace: 4.0,
                ..ControlConfig::default()
            },
        )
        .with_deferred_pause(true);
        let bus = control.bus();
        bus.set_machine_attached(true);

        let driver_bus = bus.clone();
        let driver = std::thread::spawn(move || -> Result<(), String> {
            let st0 = driver_bus.wait_until_paused(Some(Duration::from_secs(5)));
            if !st0.paused || !st0.route_active || st0.flip != Some(0) {
                return Err(format!("expected paused mid-route at flip 0, got {st0:?}"));
            }
            let st3 =
                driver_bus.dispatch_sync(Command::Step { flips: 3 }, Some(Duration::from_secs(5)));
            if !st3.ok || st3.status.flip != Some(3) || !st3.status.paused {
                return Err(format!("expected paused mid-route at flip 3, got {st3:?}"));
            }
            let _ = driver_bus.dispatch(Command::Resume);
            Ok(())
        });

        let mut machine = Machine::new(&Title::STUB, &mut control).map_err(|e| e.to_string())?;
        machine.load_stub().map_err(|e| e.to_string())?;
        machine
            .arena
            .write(stub::ENTRY, &multi_flip_stub(10))
            .map_err(|e| e.to_string())?;
        machine.route = Some(Route::parse(route_text).map_err(|e| e.to_string())?);
        let obs_bus = bus.clone();
        machine.set_flip_observer(Box::new(move |m, h| {
            service_flip_boundary(&obs_bus, m, h);
        }));

        let mut log =
            RunLog::create("paced-route-ctl", crate::cli::Trace::Off).map_err(|e| e.to_string())?;
        let finish = machine.run(&mut control, &mut log, 100_000);
        let digest = machine.state_digest();
        control.mark_finished(&finish, &digest);
        let _ = std::fs::remove_dir_all(log.dir());

        driver
            .join()
            .map_err(|_| "driver thread panicked".to_owned())??;

        assert_eq!(finish, ref_finish);
        assert_eq!(digest, ref_digest);
        assert!(!bus.status().route_active);
        Ok(())
    }

    #[test]
    fn abort_route_without_defer_pause_preserves_same_flip_input_and_release_order(
    ) -> Result<(), String> {
        let route_text = "\
#lego-legacy-route 1
flip 1 move 100 80
flip 1 key Up down
flip 1 down left
flip 2 move 150 90
flip 8 key Up up
flip 8 up left
";
        let route = Route::parse(route_text).map_err(|e| e.to_string())?;

        // Default ControlHost::new has defer_pause = false (no service_flip_boundary).
        let mut control = ControlHost::new(
            Headless::new(),
            ControlConfig {
                title: &Title::STUB,
                mode: ExecMode::Step,
                owner: InputOwner::Agent,
                pace_route: true,
                pace: 4.0,
                ..ControlConfig::default()
            },
        );
        let bus = control.bus();

        let driver_bus = bus.clone();
        let driver = std::thread::spawn(move || -> Result<(), String> {
            // Pause on flip 0, then step to flip 2 so flip 1's held inputs are active.
            let st0 = driver_bus.wait_until_paused(Some(Duration::from_secs(5)));
            if !st0.paused || st0.flip != Some(0) || !st0.route_active {
                return Err(format!("unexpected flip 0 status: {st0:?}"));
            }
            let st2 =
                driver_bus.dispatch_sync(Command::Step { flips: 2 }, Some(Duration::from_secs(5)));
            if !st2.ok
                || st2.status.flip != Some(2)
                || !st2.status.paused
                || !st2.status.route_active
            {
                return Err(format!("unexpected flip 2 status: {st2:?}"));
            }
            if !st2.status.held_keys.contains(&0xc8)
                || !driver_bus.held_buttons().contains(&Button::Left)
            {
                return Err(format!(
                    "expected mirrored held key/button at flip 2: keys={:?} btns={:?}",
                    st2.status.held_keys,
                    driver_bus.held_buttons()
                ));
            }

            // While paused in pause_loop (machine = None), atomically abort_route +
            // switch to Live/Shared AND queue a same-flip re-press of Up + Move(444, 222).
            let combo = driver_bus.dispatch_batch(vec![
                Command::AbortRoute,
                Command::SetOwner(InputOwner::Shared),
                Command::Act {
                    action: Action::Move {
                        x: 444,
                        y: 222,
                        glide_flips: 1,
                    },
                    auto_step: false,
                },
                Command::Act {
                    action: Action::KeyHold {
                        key: "Up".to_owned(),
                        hold_flips: 1,
                        hold_ms: None,
                    },
                    auto_step: false,
                },
                Command::SetMode {
                    mode: ExecMode::Live,
                    step_uncapped: None,
                    pace_route: Some(true),
                },
            ]);
            if !combo.ok || combo.status.route_active {
                return Err(format!("expected immediate abort in combo: {combo:?}"));
            }

            // Poll status until finished; route_active must never flicker back to true.
            for _ in 0..500 {
                let st = driver_bus.status();
                if st.route_active {
                    return Err(format!("route_active flickered true after abort: {st:?}"));
                }
                if st.finished {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        });

        let mut machine = Machine::new(&Title::STUB, &mut control).map_err(|e| e.to_string())?;
        machine.load_stub().map_err(|e| e.to_string())?;
        machine
            .arena
            .write(stub::ENTRY, &multi_flip_stub(10))
            .map_err(|e| e.to_string())?;
        machine.route = Some(route);
        machine.recording = Some(Route::new());

        let mut log = RunLog::create("abort-no-defer-test", crate::cli::Trace::Off)
            .map_err(|e| e.to_string())?;
        let finish = machine.run(&mut control, &mut log, 100_000);
        let digest = machine.state_digest();
        control.mark_finished(&finish, &digest);
        let _ = std::fs::remove_dir_all(log.dir());

        driver
            .join()
            .map_err(|_| "driver thread panicked".to_owned())??;

        assert_eq!(finish.flips, 10);
        assert!(!machine.route_active());
        assert!(machine.state.keys_down.is_empty());
        assert!(!machine.state.mouse_down && !machine.state.right_down);
        assert!(bus.status().held_keys.is_empty());
        assert!(bus.held_buttons().is_empty());

        // On flip 2: synthetic releases MUST precede the same-flip queued Move(444, 222) and KeyDown(Up),
        // and the aborted flip 2 route Move(150, 90) and flip 8 events must never fire.
        let flip2_events: Vec<Input> = machine
            .input
            .iter()
            .filter_map(|((f, _), ev)| (*f == 2).then_some(*ev))
            .collect();
        let pos_key_up = flip2_events
            .iter()
            .position(|ev| {
                *ev == Input::Key {
                    code: 0xc8,
                    down: false,
                }
            })
            .ok_or_else(|| format!("missing KeyUp(Up) on flip 2: {flip2_events:?}"))?;
        let pos_btn_up = flip2_events
            .iter()
            .position(|ev| *ev == Input::Up(Button::Left))
            .ok_or_else(|| format!("missing Up(Left) on flip 2: {flip2_events:?}"))?;
        let pos_move = flip2_events
            .iter()
            .position(|ev| *ev == Input::Move { x: 444, y: 222 })
            .ok_or_else(|| format!("same-flip Move(444, 222) was dropped: {flip2_events:?}"))?;
        let pos_key_down = flip2_events
            .iter()
            .position(|ev| {
                *ev == Input::Key {
                    code: 0xc8,
                    down: true,
                }
            })
            .ok_or_else(|| format!("same-flip KeyDown(Up) was dropped: {flip2_events:?}"))?;
        assert!(pos_key_up < pos_move && pos_btn_up < pos_move);
        assert!(pos_key_up < pos_key_down && pos_btn_up < pos_key_down);
        assert!(!flip2_events.contains(&Input::Move { x: 150, y: 90 }));
        assert!(!machine.input.iter().any(|((f, _), _)| *f == 8));
        Ok(())
    }
}
