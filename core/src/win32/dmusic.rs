//! DirectMusic COM interfaces and declared-clock playback engine.
//!
//! Implements the Windows 98 SE / DirectX 6.1–7 DirectMusic COM surface
//! (`IDirectMusic`, `IDirectMusicPort`, `IDirectMusicPerformance`,
//! `IDirectMusicLoader`, `IDirectMusicSegment`, `IDirectMusicStyle`,
//! `IDirectMusicComposer`, `IDirectMusicBand`) driving [`crate::dmusic`] into
//! [`crate::sound::Mixer`] (and its [`crate::synth::Synth`], ADR-0008).
//!
//! Strictly generic, zero title keying, deterministic on the declared clock,
//! and exhaustively snapshotted in `LLSNAP v2`.

use super::{ComState, Ctx};
use crate::com::{
    self, iid_text, method, ok, read_iid, wall, Interface, ADD_REF, E_NOINTERFACE, QUERY_INTERFACE,
    RELEASE, S_OK,
};
use crate::cpu::Stop;
use crate::dls;
use crate::dmusic::{
    active_millibpm, active_time_sig, nanos_to_ticks, parse_band, parse_segment, parse_style,
    render_measure, ticks_to_nanos, Segment, Style, StyleRef, DEFAULT_MILLIBPM,
    DMUS_NOTIFICATION_SEGABORT, DMUS_NOTIFICATION_SEGALMOSTEND, DMUS_NOTIFICATION_SEGEND,
    DMUS_NOTIFICATION_SEGLOOP, DMUS_NOTIFICATION_SEGSTART,
};
use crate::guest::GuestMem;
use crate::snap::{snap_btree_map, snap_option, snap_vec, snap_vec_deque, Snap, Visitor};
use crate::sound::{Mixer, RATE};
use std::collections::{BTreeMap, VecDeque};

const S_FALSE: u32 = 1;
const E_OUTOFMEMORY: u32 = 0x8007_000e;
const E_INVALIDARG: u32 = 0x8007_0057;
const E_POINTER: u32 = 0x8000_4003;
const DMUS_E_LOADER_OBJECTNOTFOUND: u32 = 0x8878_1161;
const DMUS_E_LOADER_FAILEDOPEN: u32 = 0x8878_1162;

/// `DMUS_OBJ_*` valid-data flags for `DMUS_OBJECTDESC`.
const DMUS_OBJ_OBJECT: u32 = 1 << 0;
const DMUS_OBJ_CLASS: u32 = 1 << 1;
const DMUS_OBJ_NAME: u32 = 1 << 2;
const DMUS_OBJ_FILENAME: u32 = 1 << 4;
const DMUS_OBJ_FULLPATH: u32 = 1 << 5;
const DMUS_OBJ_MEMORY: u32 = 1 << 10;

/// `DMUS_SEGF_SECONDARY`: play as a secondary segment (e.g., motif) without
/// replacing the active primary segment.
const DMUS_SEGF_SECONDARY: u32 = 0x0000_0080;
/// `DMUS_SEGF_MEASURE`: align segment start to the next measure boundary.
const DMUS_SEGF_MEASURE: u32 = 0x0000_2000;

/// `DMUS_PMSGF_REFTIME | DMUS_PMSGF_MUSICTIME` and `DMUS_PMSGT_NOTIFICATION`.
const DMUS_PMSGF_BOTH_TIMES: u32 = 0x0000_0003;
const DMUS_PMSGT_NOTIFICATION: u32 = 6;
/// `DMUS_NOTIFICATION_PMSG` size under MSVC 32-bit `pack(8)` (`dmusici.h`).
const DMUS_NOTIFICATION_PMSG_SIZE: u32 = 0x58;
/// Cap undrained notifications so a silent guest cannot exhaust memory.
const MAX_NOTIFICATIONS: usize = 1024;

/// Well-known DirectMusic GUID strings.
const IID_IUNKNOWN: &str = "00000000-0000-0000-c000-000000000046";
const CLSID_DM_SEGMENT: &str = "d2ac2882-b39b-11d1-8704-00600893b1bd";
const CLSID_DM_STYLE: &str = "d2ac288a-b39b-11d1-8704-00600893b1bd";
const CLSID_DM_BAND: &str = "79ba9e00-b6ee-11d1-86be-00c04fbf8fef";
const CLSID_DM_COLLECTION: &str = "480ff4b0-28b2-11d1-bef7-00c04fbf8fef";
const GUID_ALL_TYPES: &str = "d2ac2893-b39b-11d1-8704-00600893b1bd";

const IID_DM_SEGMENT: &str = "f96029a2-4282-11d2-8717-00600893b1bd";
const IID_DM_STYLE: &str = "d2ac28bd-b39b-11d1-8704-00600893b1bd";
const IID_DM_BAND: &str = "d2ac28c0-b39b-11d1-8704-00600893b1bd";
const IID_DM_COLLECTION: &str = "d2ac287c-b39b-11d1-8704-00600893b1bd";

const GUID_DOWNLOAD: &str = "d2ac28a7-b39b-11d1-8704-00600893b1bd";
const GUID_UNLOAD: &str = "d2ac28a8-b39b-11d1-8704-00600893b1bd";
const GUID_CONNECT_TO_DLS_COLLECTION: &str = "1db1ae6b-e92e-11d1-a8c5-00c04fa3726e";
const GUID_PERF_MASTER_VOLUME: &str = "d2ac28b1-b39b-11d1-8704-00600893b1bd";
const GUID_PERF_MASTER_GROOVE_LEVEL: &str = "d2ac28b2-b39b-11d1-8704-00600893b1bd";
const GUID_PERF_MASTER_VOLUME_ALT: &str = "d2ac28b3-b39b-11d1-8704-00600893b1bd";
const GUID_PERF_AUTO_DOWNLOAD: &str = "fb09565b-3631-11d2-bcb8-00a0c922e6eb";

const GUID_NOTIFICATION_SEGMENT_BYTES: [u8; 16] = [
    0x99, 0x28, 0xac, 0xd2, 0x9b, 0xb3, 0xd1, 0x11, 0x87, 0x04, 0x00, 0x60, 0x08, 0x93, 0xb1, 0xbd,
];
const GUID_NOTIFICATION_MEASUREANDBEAT_BYTES: [u8; 16] = [
    0x9a, 0x28, 0xac, 0xd2, 0x9b, 0xb3, 0xd1, 0x11, 0x87, 0x04, 0x00, 0x60, 0x08, 0x93, 0xb1, 0xbd,
];

/// One file discovered by `IDirectMusicLoader::ScanDirectory`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScannedObject {
    pub class_guid: [u8; 16],
    pub object_guid: [u8; 16],
    pub name: String,
    pub filename: String,
    pub full_path: String,
}

/// One loaded DirectMusic style held by the loader/COM table.
///
/// File-backed styles keep `source_path` and omit `parsed` from `LLSNAP v2`
/// snapshots, rehydrating lazily from `Tree` on cold restore.
#[derive(Clone, Debug, Default)]
pub struct LoadedStyle {
    pub guid: [u8; 16],
    pub name: String,
    pub filename: String,
    pub source_path: Option<String>,
    pub raw_memory: Vec<u8>,
    pub parsed: Option<Style>,
}

/// One loaded DirectMusic DLS collection (`IDirectMusicCollection`).
///
/// File-backed collections keep `source_path` and omit `parsed` from `LLSNAP v2`
/// snapshots, rehydrating lazily from `Tree` on cold restore without duplicating
/// multi-megabyte wavetables into snapshot files.
#[derive(Clone, Debug, Default)]
pub struct LoadedCollection {
    pub source_path: Option<String>,
    pub raw_memory: Vec<u8>,
    pub parsed: Option<dls::Bank>,
}

/// One queued DirectMusic notification message awaiting `GetNotificationPMsg`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Notification {
    pub guid_type: [u8; 16],
    pub option: u32,
    pub field1: u32,
    pub field2: u32,
    pub music_time: u32,
    pub ref_time: u64,
}

/// Active segment playback cursor on the declared clock.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayingSegment {
    /// COM identity of the playing `IDirectMusicSegment`.
    pub seg_id: u32,
    /// Declared nanosecond timestamp of the current anchor point.
    pub anchor_nanos: u64,
    /// Music tick at `anchor_nanos`.
    pub anchor_tick: u32,
    /// Active tempo in millibpm from `anchor_nanos`.
    pub millibpm: u32,
    /// Next measure start tick to expand into MIDI events.
    pub next_measure_tick: u32,
    /// Next beat boundary tick for `GUID_NOTIFICATION_MEASUREANDBEAT`.
    pub next_beat_tick: u32,
    /// Cumulative measure index since this segment started.
    pub measure_index: u32,
    /// Beat index within the current measure (`0..beats_per_measure`).
    pub beat_index: u32,
    /// Remaining loop repeats (`u32::MAX` = infinite).
    pub repeats_left: u32,
    /// Whether `DMUS_NOTIFICATION_SEGALMOSTEND` has already been sent for this playthrough.
    pub almost_end_sent: bool,
}

impl PlayingSegment {
    /// Active music tick on the declared clock at `now_nanos`.
    #[must_use]
    pub fn current_tick(&self, now_nanos: u64) -> u32 {
        let elapsed_ns = now_nanos.saturating_sub(self.anchor_nanos);
        self.anchor_tick.saturating_add(
            nanos_to_ticks(elapsed_ns, self.millibpm).min(u64::from(u32::MAX)) as u32,
        )
    }
}

/// Full machine DirectMusic runtime state.
#[derive(Default)]
pub struct DirectMusic {
    /// Search directories keyed by lowercase GUID text (or `GUID_ALL_TYPES`).
    pub search_dirs: BTreeMap<String, String>,
    /// Scanned directory entries per class GUID text (`ScanDirectory` / `EnumObject`).
    pub scanned: BTreeMap<String, Vec<ScannedObject>>,
    /// Loaded segments keyed by their COM identity.
    pub segments: BTreeMap<u32, Segment>,
    /// Live `IDirectMusicSegmentState` COM identities mapped to their segment COM identity (#447).
    pub segment_states: BTreeMap<u32, u32>,
    /// Loaded styles keyed by their COM identity (or low auto-loaded IDs `1..`).
    pub styles: BTreeMap<u32, LoadedStyle>,
    /// Loaded custom DLS collections keyed by their COM identity.
    pub collections: BTreeMap<u32, LoadedCollection>,
    /// Custom DLS collection COM identity connected to each segment via
    /// `GUID_ConnectToDLSCollection`.
    pub segment_collections: BTreeMap<u32, u32>,
    /// Custom DLS collection currently active in `Mixer::synth` (`None` when
    /// running on a title's declared external GM bank, ADR-0008).
    pub active_collection: Option<u32>,
    /// Monotonic low internal ID counter (`1..`) for segment-referenced `.sty`
    /// files auto-loaded without allocating guest COM objects.
    pub next_auto_style_id: u32,
    /// Win32 event handle registered via `SetNotificationHandle`.
    pub notify_event: u32,
    /// Enabled notification types.
    pub notify_segment: bool,
    pub notify_measure_beat: bool,
    /// Queued notifications waiting for `GetNotificationPMsg`.
    pub notifications: VecDeque<Notification>,
    /// Guest DirectSound buffer identity bound via `IDirectMusicPort::SetDirectSound`.
    pub bound_dsound_buffer: u32,
    /// Master groove level offset (`GUID_PerfMasterGrooveLevel`, signed `i8`).
    pub master_groove_offset: i8,
    /// Master volume (`GUID_PerfMasterVolume`, hundredths of a dB).
    pub master_volume: i32,
    /// Auto-download flag (`GUID_PerfAutoDownload`).
    pub auto_download: bool,
    /// Active per-channel band transposition in semitones (`DMUS_IO_INST_TRANSPOSE`).
    pub channel_transpose: [i16; 16],
    /// Currently playing primary segment.
    pub playing: Option<PlayingSegment>,
    /// Segment queued with `DMUS_SEGF_MEASURE` to start at the next measure boundary.
    pub pending_segment: Option<u32>,
    /// Pending timestamped MIDI short messages `(fire_nanos, packed_short_msg)` sorted ascending.
    pub midi_queue: VecDeque<(u64, u32)>,
    /// Currently sounding MIDI notes per channel (bit `k` = key `k`), for clean note-off on Stop.
    pub sounding: [u128; 16],
}

impl DirectMusic {
    /// True while a segment is playing or scheduled MIDI events remain to be delivered.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.playing.is_some() || !self.midi_queue.is_empty()
    }

    /// True if `dsound_buf_identity` is the DirectSound buffer bound to a DirectMusic port.
    #[must_use]
    pub fn is_bound_dsound_buffer(&self, dsound_buf_identity: u32) -> bool {
        self.bound_dsound_buffer != 0 && self.bound_dsound_buffer == dsound_buf_identity
    }

    /// Rehydrate parsed [`Style`] and custom [`dls::Bank`] bodies from `Tree`
    /// (or embedded memory bytes) after cold `LLSNAP v2` restore, and reattach
    /// any active custom DLS collection to `mixer`'s synth without disturbing
    /// live voices or controllers.
    ///
    /// # Errors
    /// Returns a corruption description if a style or collection's backing data
    /// is missing/invalid, or if a snapshot with a synth has no backing bank.
    /// Any placeholder synth left awaiting a bank is cleared before returning `Err`.
    pub fn rehydrate_assets<F>(
        &mut self,
        read_file: F,
        mixer: &mut Mixer,
    ) -> Result<(), &'static str>
    where
        F: FnMut(&str) -> Option<Vec<u8>>,
    {
        let res = self.rehydrate_assets_inner(read_file, mixer);
        if res.is_err() {
            mixer.clear_awaiting_synth();
        }
        res
    }

    fn rehydrate_assets_inner<F>(
        &mut self,
        mut read_file: F,
        mixer: &mut Mixer,
    ) -> Result<(), &'static str>
    where
        F: FnMut(&str) -> Option<Vec<u8>>,
    {
        for entry in self.styles.values_mut() {
            if entry.parsed.is_some() {
                continue;
            }
            let bytes = read_asset_bytes(
                entry.source_path.as_deref(),
                &entry.raw_memory,
                &mut read_file,
                "dmusic style missing from tree",
                "dmusic style missing backing bytes",
            )?;
            entry.parsed = Some(parse_style(&bytes).map_err(|_| "dmusic style rehydrate failed")?);
        }
        for entry in self.collections.values_mut() {
            if entry.parsed.is_some() {
                continue;
            }
            let bytes = read_asset_bytes(
                entry.source_path.as_deref(),
                &entry.raw_memory,
                &mut read_file,
                "dmusic collection missing from tree",
                "dmusic collection missing backing bytes",
            )?;
            entry.parsed =
                Some(dls::Bank::parse(&bytes).map_err(|_| "dmusic collection rehydrate failed")?);
        }
        if let Some(active_id) = self.active_collection {
            let bank = self
                .collections
                .get(&active_id)
                .and_then(|c| c.parsed.as_ref())
                .cloned()
                .ok_or("dmusic active collection missing")?;
            mixer.rehydrate_synth_bank(bank)?;
        } else if mixer.synth_awaiting_bank() {
            return Err("mixer synth missing bank");
        }
        Ok(())
    }

    fn needs_bank_switch(&self, seg_id: u32, mixer: &Mixer) -> bool {
        let Some(&coll_id) = self.segment_collections.get(&seg_id) else {
            return false;
        };
        self.active_collection != Some(coll_id) || !mixer.midi_out()
    }

    /// Bind `seg_id`'s connected custom DLS collection (if any) onto `mixer`'s
    /// synth. Leaves preloaded external GM banks (ADR-0008) untouched when the
    /// segment has no connected custom collection.
    pub fn bind_segment_collection(&mut self, seg_id: u32, mixer: &mut Mixer) {
        let Some(&coll_id) = self.segment_collections.get(&seg_id) else {
            return;
        };
        if self.active_collection == Some(coll_id) && mixer.midi_out() {
            return;
        }
        let Some(bank) = self
            .collections
            .get(&coll_id)
            .and_then(|c| c.parsed.as_ref())
            .cloned()
        else {
            return;
        };
        mixer.set_synth_bank(bank, dsound_volume_to_synth_attenuation(self.master_volume));
        self.sounding = [0; 16];
        self.active_collection = Some(coll_id);
    }

    /// Advance DirectMusic sequencing up to `now_nanos`, delivering all due MIDI
    /// messages into `mixer` and returning the notification event handle to signal
    /// if any new notification was enqueued.
    pub fn advance(
        &mut self,
        now_nanos: u64,
        mixer: &mut Mixer,
        mem: &dyn GuestMem,
    ) -> Option<u32> {
        let prev = self.notifications.len();
        self.step_sequencer(now_nanos, mixer, mem);
        self.drain_midi(now_nanos, mixer);
        self.notify_if_queued(prev)
    }

    /// Queue a segment for playback (immediately if idle or non-measure-aligned,
    /// otherwise at the next measure boundary; `DMUS_SEGF_SECONDARY` layers onto
    /// the MIDI queue without replacing the primary segment or clobbering an
    /// already-open primary synth bank).
    pub fn play_segment(
        &mut self,
        seg_id: u32,
        flags: u32,
        now_nanos: u64,
        mixer: &mut Mixer,
        mem: &dyn GuestMem,
    ) -> Option<u32> {
        if !self.segments.contains_key(&seg_id) {
            return None;
        }
        let prev = self.notifications.len();
        if (flags & DMUS_SEGF_SECONDARY) != 0 {
            if !mixer.midi_out() && self.needs_bank_switch(seg_id, mixer) {
                mixer.catch_up(now_nanos, mem);
                self.bind_segment_collection(seg_id, mixer);
            }
            self.play_secondary_segment(seg_id, now_nanos);
            self.drain_midi(now_nanos, mixer);
        } else if (flags & DMUS_SEGF_MEASURE) != 0 && self.playing.is_some() {
            self.pending_segment = Some(seg_id);
        } else {
            if self.playing.is_some() {
                self.midi_queue.clear();
                self.silence_and_reset(now_nanos, mixer);
                self.push_segment_notif(DMUS_NOTIFICATION_SEGABORT, 0, now_nanos);
            }
            self.pending_segment = None;
            if self.needs_bank_switch(seg_id, mixer) {
                mixer.catch_up(now_nanos, mem);
                self.bind_segment_collection(seg_id, mixer);
            }
            self.start_segment_now(seg_id, now_nanos);
            self.step_sequencer(now_nanos, mixer, mem);
            self.drain_midi(now_nanos, mixer);
        }
        self.notify_if_queued(prev)
    }

    fn play_secondary_segment(&mut self, seg_id: u32, now_nanos: u64) {
        let Some(seg) = self.segments.get(&seg_id).cloned() else {
            return;
        };
        let start_tick = seg.play_start;
        let time_sig = active_time_sig(&seg, start_tick, self.active_style(&seg, start_tick));
        let measure_ticks = (time_sig.measure_ticks() as u32).max(1);
        let seg_len = seg.length.max(measure_ticks);
        let mut tick = start_tick;
        let mut cursor_ns = now_nanos;
        let mut transpose = self.channel_transpose;
        for _ in 0..16 {
            if tick >= seg_len {
                break;
            }
            let bpm = if seg.tempo_disabled {
                self.playing
                    .as_ref()
                    .map_or(DEFAULT_MILLIBPM, |p| p.millibpm)
            } else {
                active_millibpm(&seg, tick, self.active_style(&seg, tick))
            };
            let mut raw = Vec::new();
            render_measure(
                &seg,
                tick,
                measure_ticks,
                self.master_groove_offset,
                &mut transpose,
                |sref| self.find_style(sref),
                &mut raw,
            );
            for (ev_tick, msg) in raw {
                let rel = u64::from(ev_tick.saturating_sub(tick));
                self.push_midi(cursor_ns.saturating_add(ticks_to_nanos(rel, bpm)), msg);
            }
            cursor_ns = cursor_ns.saturating_add(ticks_to_nanos(u64::from(measure_ticks), bpm));
            tick = tick.saturating_add(measure_ticks);
        }
    }

    /// Stop active playback (or a specific segment when `filter_seg` is `Some`)
    /// and silence all sounding notes immediately.
    pub fn stop_playback(
        &mut self,
        filter_seg: Option<u32>,
        now_nanos: u64,
        mixer: &mut Mixer,
    ) -> Option<u32> {
        let prev = self.notifications.len();
        if let Some(target) = filter_seg {
            if self.pending_segment == Some(target) {
                self.pending_segment = None;
            }
            if self.playing.as_ref().is_none_or(|p| p.seg_id != target) {
                return None;
            }
        } else {
            self.pending_segment = None;
        }
        let was_playing = self.playing.take().is_some();
        self.midi_queue.clear();
        self.silence_and_reset(now_nanos, mixer);
        if was_playing {
            self.push_segment_notif(DMUS_NOTIFICATION_SEGABORT, 0, now_nanos);
        }
        self.notify_if_queued(prev)
    }

    fn notify_if_queued(&self, prev: usize) -> Option<u32> {
        (self.notifications.len() > prev && self.notify_event != 0).then_some(self.notify_event)
    }

    fn start_segment_now(&mut self, seg_id: u32, now_nanos: u64) {
        let Some(seg) = self.segments.get(&seg_id) else {
            return;
        };
        let start_tick = seg.play_start;
        let millibpm = if seg.tempo_disabled {
            self.playing
                .as_ref()
                .map_or(DEFAULT_MILLIBPM, |p| p.millibpm)
        } else {
            active_millibpm(seg, start_tick, self.active_style(seg, start_tick))
        };
        let repeats = seg.repeats;
        self.channel_transpose = [0; 16];
        self.playing = Some(PlayingSegment {
            seg_id,
            anchor_nanos: now_nanos,
            anchor_tick: start_tick,
            millibpm,
            next_measure_tick: start_tick,
            next_beat_tick: start_tick,
            measure_index: 0,
            beat_index: 0,
            repeats_left: repeats,
            almost_end_sent: false,
        });
        self.push_segment_notif(DMUS_NOTIFICATION_SEGSTART, start_tick, now_nanos);
    }

    fn step_sequencer(&mut self, now_nanos: u64, mixer: &mut Mixer, mem: &dyn GuestMem) {
        for _ in 0..256 {
            let Some(cur_ref) = self.playing.as_ref() else {
                break;
            };
            if !self.segments.contains_key(&cur_ref.seg_id) {
                self.playing = None;
                break;
            }
            let cur_tick = cur_ref.current_tick(now_nanos);
            if cur_ref.next_measure_tick > cur_tick && cur_ref.next_beat_tick > cur_tick {
                break;
            }
            let cur = cur_ref.clone();
            let Some(seg) = self.segments.get(&cur.seg_id).cloned() else {
                self.playing = None;
                break;
            };
            let time_sig = active_time_sig(
                &seg,
                cur.next_measure_tick,
                self.active_style(&seg, cur.next_measure_tick),
            );
            let beat_ticks = (time_sig.beat_ticks() as u32).max(1);
            let measure_ticks = (time_sig.measure_ticks() as u32).max(beat_ticks);
            let beats_per_measure = u32::from(time_sig.beats_per_measure.max(1));
            let seg_len = seg.length.max(measure_ticks);

            // Process measure boundary (segment switch / loop / end / measure expansion)
            // before emitting a beat at or past the same tick so old-segment beats
            // never bleed across a switch or loop.
            let measure_due = cur.next_measure_tick <= cur_tick;
            let beat_due = cur.next_beat_tick <= cur_tick && cur.next_beat_tick < seg_len;

            if measure_due && (!beat_due || cur.next_measure_tick <= cur.next_beat_tick) {
                let boundary_ns = cur.anchor_nanos.saturating_add(ticks_to_nanos(
                    u64::from(cur.next_measure_tick.saturating_sub(cur.anchor_tick)),
                    cur.millibpm,
                ));

                if let Some(next_id) = self.pending_segment.take() {
                    self.midi_queue.retain(|&(t, _)| t < boundary_ns);
                    if self.needs_bank_switch(next_id, mixer) {
                        self.drain_midi(boundary_ns, mixer);
                        mixer.catch_up(boundary_ns, mem);
                        self.bind_segment_collection(next_id, mixer);
                    }
                    self.schedule_channel_reset(boundary_ns);
                    self.push_segment_notif(
                        DMUS_NOTIFICATION_SEGABORT,
                        cur.next_measure_tick,
                        boundary_ns,
                    );
                    self.start_segment_now(next_id, boundary_ns);
                    continue;
                }

                let has_explicit_loop = seg.loop_end > seg.loop_start && seg.loop_end <= seg_len;
                let loop_end = if has_explicit_loop {
                    seg.loop_end
                } else {
                    seg_len
                };
                if cur.next_measure_tick >= loop_end {
                    if cur.repeats_left > 0 {
                        let next_repeats = if cur.repeats_left == u32::MAX {
                            u32::MAX
                        } else {
                            cur.repeats_left - 1
                        };
                        let restart_tick = if has_explicit_loop { seg.loop_start } else { 0 };
                        let next_bpm = if seg.tempo_disabled {
                            cur.millibpm
                        } else {
                            active_millibpm(
                                &seg,
                                restart_tick,
                                self.active_style(&seg, restart_tick),
                            )
                        };
                        self.push_segment_notif(
                            DMUS_NOTIFICATION_SEGLOOP,
                            restart_tick,
                            boundary_ns,
                        );
                        if let Some(p) = self.playing.as_mut() {
                            p.anchor_nanos = boundary_ns;
                            p.anchor_tick = restart_tick;
                            p.millibpm = next_bpm;
                            p.next_measure_tick = restart_tick;
                            p.next_beat_tick = restart_tick;
                            p.beat_index = 0;
                            p.repeats_left = next_repeats;
                            p.almost_end_sent = false;
                        }
                        continue;
                    }
                    self.schedule_channel_reset(boundary_ns);
                    self.push_segment_notif(
                        DMUS_NOTIFICATION_SEGEND,
                        cur.next_measure_tick,
                        boundary_ns,
                    );
                    self.playing = None;
                    break;
                }

                if !cur.almost_end_sent
                    && cur.repeats_left == 0
                    && cur.next_measure_tick.saturating_add(measure_ticks) >= seg_len
                {
                    self.push_segment_notif(
                        DMUS_NOTIFICATION_SEGALMOSTEND,
                        cur.next_measure_tick,
                        boundary_ns,
                    );
                    if let Some(p) = self.playing.as_mut() {
                        p.almost_end_sent = true;
                    }
                }

                let measure_bpm = if seg.tempo_disabled {
                    cur.millibpm
                } else {
                    active_millibpm(
                        &seg,
                        cur.next_measure_tick,
                        self.active_style(&seg, cur.next_measure_tick),
                    )
                };
                let mut transpose = self.channel_transpose;
                let mut raw_events = Vec::new();
                render_measure(
                    &seg,
                    cur.next_measure_tick,
                    measure_ticks,
                    self.master_groove_offset,
                    &mut transpose,
                    |sref| self.find_style(sref),
                    &mut raw_events,
                );
                self.channel_transpose = transpose;
                for (ev_tick, msg) in raw_events {
                    let rel_ticks = u64::from(ev_tick.saturating_sub(cur.next_measure_tick));
                    let fire_ns =
                        boundary_ns.saturating_add(ticks_to_nanos(rel_ticks, measure_bpm));
                    self.push_midi(fire_ns, msg);
                }

                if let Some(p) = self.playing.as_mut() {
                    if p.millibpm != measure_bpm {
                        p.anchor_nanos = boundary_ns;
                        p.anchor_tick = cur.next_measure_tick;
                        p.millibpm = measure_bpm;
                    }
                    p.next_measure_tick = cur.next_measure_tick.saturating_add(measure_ticks);
                }
                continue;
            }

            if beat_due {
                let event_ns = cur.anchor_nanos.saturating_add(ticks_to_nanos(
                    u64::from(cur.next_beat_tick.saturating_sub(cur.anchor_tick)),
                    cur.millibpm,
                ));
                if self.notify_measure_beat {
                    self.push_notif(Notification {
                        guid_type: GUID_NOTIFICATION_MEASUREANDBEAT_BYTES,
                        option: 0,
                        field1: cur.beat_index,
                        field2: cur.measure_index,
                        music_time: cur.next_beat_tick,
                        ref_time: event_ns / 100,
                    });
                }
                if let Some(p) = self.playing.as_mut() {
                    p.next_beat_tick = p.next_beat_tick.saturating_add(beat_ticks);
                    p.beat_index += 1;
                    if p.beat_index >= beats_per_measure {
                        p.beat_index = 0;
                        p.measure_index += 1;
                    }
                }
                continue;
            }

            break;
        }
    }

    fn push_midi(&mut self, fire_nanos: u64, msg: u32) {
        let pos = self.midi_queue.partition_point(|&(t, _)| t <= fire_nanos);
        self.midi_queue.insert(pos, (fire_nanos, msg));
    }

    fn drain_midi(&mut self, now_nanos: u64, mixer: &mut Mixer) {
        while let Some(&(fire_ns, msg)) = self.midi_queue.front() {
            if fire_ns > now_nanos {
                break;
            }
            self.midi_queue.pop_front();
            self.track_sounding(msg);
            let delivered = mixer.midi(fire_ns, msg);
            debug_assert!(
                delivered || !mixer.midi_out(),
                "MIDI message dropped with active synth"
            );
        }
    }

    fn track_sounding(&mut self, msg: u32) {
        let status = (msg & 0xff) as u8;
        let ch = usize::from(status & 0x0f);
        let key = (msg >> 8) & 0x7f;
        let vel = ((msg >> 16) & 0x7f) as u8;
        match status & 0xf0 {
            0x90 if vel > 0 => self.sounding[ch] |= 1u128 << key,
            0x80 | 0x90 => self.sounding[ch] &= !(1u128 << key),
            0xb0 if key == 120 || (123..=127).contains(&key) => self.sounding[ch] = 0,
            _ => {}
        }
    }

    /// Schedule All Notes Off (CC 123) and center pitch bend (8192) on all 16
    /// channels at `at_nanos` so no queued or active note can stick across a
    /// segment boundary or end.
    fn schedule_channel_reset(&mut self, at_nanos: u64) {
        for ch in 0..16u32 {
            self.push_midi(at_nanos, 0xb0 | ch | (123 << 8));
            self.push_midi(at_nanos, 0xe0 | ch | (0x40 << 16));
        }
    }

    fn silence_and_reset(&mut self, at_nanos: u64, mixer: &mut Mixer) {
        let sounding = std::mem::take(&mut self.sounding);
        for (ch, mask) in sounding.into_iter().enumerate() {
            let c = ch as u32;
            if mask != 0 {
                for key in 0..128u32 {
                    if (mask & (1u128 << key)) != 0 {
                        let _ = mixer.midi(at_nanos, 0x80 | c | (key << 8));
                    }
                }
            }
            let _ = mixer.midi(at_nanos, 0xe0 | c | (0x40 << 16));
        }
    }

    fn push_notif(&mut self, notif: Notification) {
        if self.notifications.len() >= MAX_NOTIFICATIONS {
            self.notifications.pop_front();
        }
        self.notifications.push_back(notif);
    }

    fn push_segment_notif(&mut self, option: u32, music_time: u32, now_nanos: u64) {
        if self.notify_segment {
            self.push_notif(Notification {
                guid_type: GUID_NOTIFICATION_SEGMENT_BYTES,
                option,
                field1: 0,
                field2: 0,
                music_time,
                ref_time: now_nanos / 100,
            });
        }
    }

    fn active_style(&self, seg: &Segment, tick: u32) -> Option<&Style> {
        seg.styles
            .iter()
            .rfind(|s| s.time <= tick)
            .and_then(|r| self.find_style(r))
    }

    fn find_loaded_style(&self, sref: &StyleRef) -> Option<&LoadedStyle> {
        let lookup = |pred: &dyn Fn(&LoadedStyle) -> bool| self.styles.values().find(|s| pred(s));
        (sref.guid != [0u8; 16])
            .then(|| lookup(&|s| s.guid == sref.guid))
            .flatten()
            .or_else(|| {
                (!sref.file.is_empty())
                    .then(|| lookup(&|s| s.filename.eq_ignore_ascii_case(&sref.file)))
                    .flatten()
            })
            .or_else(|| {
                (!sref.name.is_empty())
                    .then(|| lookup(&|s| s.name.eq_ignore_ascii_case(&sref.name)))
                    .flatten()
            })
    }

    fn find_style(&self, sref: &StyleRef) -> Option<&Style> {
        self.find_loaded_style(sref).and_then(|s| s.parsed.as_ref())
    }
}

fn read_asset_bytes<F>(
    source_path: Option<&str>,
    raw_memory: &[u8],
    read_file: &mut F,
    missing_tree: &'static str,
    missing_bytes: &'static str,
) -> Result<Vec<u8>, &'static str>
where
    F: FnMut(&str) -> Option<Vec<u8>>,
{
    if let Some(path) = source_path {
        read_file(path).ok_or(missing_tree)
    } else if !raw_memory.is_empty() {
        Ok(raw_memory.to_vec())
    } else {
        Err(missing_bytes)
    }
}

/// Convert DirectSound `SetVolume` hundredths of a decibel (`-10000..=0`) into
/// [`crate::synth::Synth::volume`] attenuation in `1/65,536` centibels.
#[must_use]
pub fn dsound_volume_to_synth_attenuation(hundredths_db: i32) -> i64 {
    let clamped = hundredths_db.clamp(-10_000, 0);
    (i64::from(-clamped) * 65_536) / 10
}

// ---------------------------------------------------------------------------
// COM Interfaces (exact DirectX 6.1/7 dmusicc.h / dmusici.h vtable layouts)
// ---------------------------------------------------------------------------

pub static DIRECT_MUSIC: Interface = Interface {
    name: "IDirectMusic",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        wall("EnumPort", 2),
        wall("CreateMusicBuffer", 3),
        method("CreatePort", 4, dm_create_port),
        wall("EnumMasterClock", 2),
        wall("GetMasterClock", 2),
        wall("SetMasterClock", 1),
        method("Activate", 1, ok),
        method("GetDefaultPort", 1, dm_get_default_port),
        method("SetDirectSound", 2, ok),
    ],
};

pub static DIRECT_MUSIC_PORT: Interface = Interface {
    name: "IDirectMusicPort",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        wall("PlayBuffer", 1),
        wall("SetReadNotificationHandle", 1),
        wall("Read", 1),
        wall("DownloadInstrument", 4),
        wall("UnloadInstrument", 1),
        wall("GetLatencyClock", 1),
        wall("GetRunningStats", 1),
        wall("Compact", 0),
        method("GetCaps", 1, port_get_caps),
        wall("DeviceIoControl", 7),
        wall("SetNumChannelGroups", 1),
        wall("GetNumChannelGroups", 1),
        method("Activate", 1, ok),
        wall("SetChannelPriority", 3),
        wall("GetChannelPriority", 3),
        method("SetDirectSound", 2, port_set_direct_sound),
        method("GetFormat", 3, port_get_format),
    ],
};

pub static DIRECT_MUSIC_PERFORMANCE: Interface = Interface {
    name: "IDirectMusicPerformance",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        method("Init", 3, perf_init),
        method("PlaySegment", 5, perf_play_segment),
        method("Stop", 4, perf_stop),
        wall("GetSegmentState", 2),
        wall("SetPrepareTime", 1),
        wall("GetPrepareTime", 1),
        wall("SetBumperLength", 1),
        wall("GetBumperLength", 1),
        method("SendPMsg", 1, perf_send_pmsg),
        wall("MusicToReferenceTime", 2),
        wall("ReferenceToMusicTime", 3),
        wall("IsPlaying", 2),
        method("GetTime", 2, perf_get_time),
        method("AllocPMsg", 2, perf_alloc_pmsg),
        method("FreePMsg", 1, perf_free_pmsg),
        wall("GetGraph", 1),
        wall("SetGraph", 1),
        method("SetNotificationHandle", 3, perf_set_notification_handle),
        method("GetNotificationPMsg", 1, perf_get_notification_pmsg),
        method("AddNotificationType", 1, |ctx, _, args| {
            set_notification_type(ctx, args, true)
        }),
        method("RemoveNotificationType", 1, |ctx, _, args| {
            set_notification_type(ctx, args, false)
        }),
        method("AddPort", 1, ok),
        wall("RemovePort", 1),
        method("AssignPChannelBlock", 3, ok),
        wall("AssignPChannel", 4),
        wall("PChannelInfo", 4),
        wall("DownloadInstrument", 8),
        method("Invalidate", 2, ok),
        method("GetParam", 6, perf_get_param),
        wall("SetParam", 5),
        method("GetGlobalParam", 3, perf_get_global_param),
        method("SetGlobalParam", 3, perf_set_global_param),
        wall("GetLatencyTime", 1),
        wall("GetQueueTime", 1),
        wall("AdjustTime", 2),
        method("CloseDown", 0, perf_close_down),
        wall("GetResolvedTime", 4),
        wall("MIDIToMusic", 5),
        wall("MusicToMIDI", 5),
        wall("TimeToRhythm", 6),
        wall("RhythmToTime", 6),
    ],
};

pub static DIRECT_MUSIC_LOADER: Interface = Interface {
    name: "IDirectMusicLoader",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        method("GetObject", 3, loader_get_object),
        wall("SetObject", 1),
        method("SetSearchDirectory", 3, loader_set_search_directory),
        method("ScanDirectory", 3, loader_scan_directory),
        wall("CacheObject", 1),
        wall("ReleaseObject", 1),
        method("ClearCache", 1, ok),
        method("EnableCache", 2, ok),
        method("EnumObject", 3, loader_enum_object),
    ],
};

pub static DIRECT_MUSIC_SEGMENT: Interface = Interface {
    name: "IDirectMusicSegment",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        method("GetLength", 1, seg_get_length),
        method("SetLength", 1, seg_set_length),
        method("GetRepeats", 1, seg_get_repeats),
        method("SetRepeats", 1, seg_set_repeats),
        wall("GetDefaultResolution", 1),
        wall("SetDefaultResolution", 1),
        wall("GetTrack", 4),
        wall("GetTrackGroup", 2),
        wall("InsertTrack", 2),
        wall("RemoveTrack", 1),
        wall("InitPlay", 3),
        wall("GetGraph", 1),
        wall("SetGraph", 1),
        wall("AddNotificationType", 1),
        wall("RemoveNotificationType", 1),
        wall("GetParam", 6),
        method("SetParam", 5, seg_set_param),
        wall("Clone", 3),
        wall("SetStartPoint", 1),
        wall("GetStartPoint", 1),
        method("SetLoopPoints", 2, seg_set_loop_points),
        method("GetLoopPoints", 2, seg_get_loop_points),
        wall("SetPChannelsUsed", 2),
    ],
};

pub static DIRECT_MUSIC_STYLE: Interface = Interface {
    name: "IDirectMusicStyle",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        wall("GetBand", 2),
        wall("EnumBand", 2),
        wall("GetDefaultBand", 1),
        wall("EnumMotif", 2),
        wall("GetMotif", 2),
        wall("GetDefaultChordMap", 1),
        wall("EnumChordMap", 2),
        wall("GetChordMap", 2),
        wall("GetTimeSignature", 1),
        wall("GetEmbellishmentLength", 4),
        wall("GetTempo", 1),
    ],
};

pub static DIRECT_MUSIC_COMPOSER: Interface = Interface {
    name: "IDirectMusicComposer",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        wall("ComposeSegmentFromTemplate", 5),
        wall("ComposeSegmentFromShape", 8),
        wall("ComposeTransition", 7),
        wall("AutoTransition", 8),
        wall("ComposeTemplateFromShape", 6),
        wall("ChangeChordMap", 3),
    ],
};

pub static DIRECT_MUSIC_BAND: Interface = Interface {
    name: "IDirectMusicBand",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        wall("CreateSegment", 1),
        wall("Download", 1),
        wall("Unload", 1),
    ],
};

pub static DIRECT_MUSIC_COLLECTION: Interface = Interface {
    name: "IDirectMusicCollection",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        wall("GetInstrument", 2),
        wall("EnumInstrument", 4),
    ],
};

pub static DIRECT_MUSIC_SEGMENT_STATE: Interface = Interface {
    name: "IDirectMusicSegmentState",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        wall("GetRepeats", 1),
        wall("GetSegment", 1),
        wall("GetStartTime", 1),
        method("GetSeek", 1, seg_state_get_seek),
        wall("GetStartPoint", 1),
    ],
};

pub static INTERFACES: &[&Interface] = &[
    &DIRECT_MUSIC,
    &DIRECT_MUSIC_PORT,
    &DIRECT_MUSIC_PERFORMANCE,
    &DIRECT_MUSIC_LOADER,
    &DIRECT_MUSIC_SEGMENT,
    &DIRECT_MUSIC_SEGMENT_STATE,
    &DIRECT_MUSIC_STYLE,
    &DIRECT_MUSIC_COMPOSER,
    &DIRECT_MUSIC_BAND,
    &DIRECT_MUSIC_COLLECTION,
];

// ---------------------------------------------------------------------------
// IDirectMusic / IDirectMusicPort methods
// ---------------------------------------------------------------------------

const CLSID_DIRECT_MUSIC_SYNTH: [u8; 16] = [
    0xd0, 0xb4, 0xc2, 0x58, 0xe7, 0x46, 0xd1, 0x11, 0x89, 0xac, 0x00, 0xa0, 0xc9, 0x05, 0x41, 0x29,
];

fn dm_get_default_port(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 {
        return Ok(E_POINTER);
    }
    ctx.mem
        .write(args[0], &CLSID_DIRECT_MUSIC_SYNTH)
        .map_err(Stop::Fault)?;
    Ok(S_OK)
}

fn port_get_caps(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    let at = args[0];
    if at == 0 {
        return Ok(E_POINTER);
    }
    let size = ctx.mem.read_u32(at).map_err(Stop::Fault)?;
    if size < 0x134 {
        return Ok(E_INVALIDARG);
    }
    ctx.mem
        .slice_mut(at, size as usize)
        .map_err(Stop::Fault)?
        .fill(0);
    // dmusicc.h: DMUS_PC_DLS | DMUS_PC_SOFTWARESYNTH | DMUS_PC_GMINHARDWARE
    // | DMUS_PC_DIRECTSOUND | DMUS_PC_SHAREABLE.
    const FLAGS: u32 = 0x0000_0001 | 0x0000_0004 | 0x0000_0010 | 0x0000_0080 | 0x0000_0100;
    ctx.mem.write_u32(at, size).map_err(Stop::Fault)?;
    ctx.mem.write_u32(at + 0x04, FLAGS).map_err(Stop::Fault)?;
    ctx.mem
        .write(at + 0x08, &CLSID_DIRECT_MUSIC_SYNTH)
        .map_err(Stop::Fault)?;
    ctx.mem.write_u32(at + 0x18, 1).map_err(Stop::Fault)?; // DMUS_PC_OUTPUTCLASS
    ctx.mem.write_u32(at + 0x1c, 1).map_err(Stop::Fault)?; // DMUS_PORT_USER_MODE_SYNTH
    ctx.mem
        .write_u32(at + 0x20, 0x7fff_ffff)
        .map_err(Stop::Fault)?; // DMUS_PC_SYSTEMMEMORY
    ctx.mem.write_u32(at + 0x24, 1000).map_err(Stop::Fault)?; // dwMaxChannelGroups
    ctx.mem.write_u32(at + 0x28, 64).map_err(Stop::Fault)?; // dwMaxVoices
    ctx.mem.write_u32(at + 0x2c, 2).map_err(Stop::Fault)?; // dwMaxAudioChannels
    ctx.mem.write_u32(at + 0x30, 0).map_err(Stop::Fault)?; // dwEffectFlags
    for (i, ch) in "Microsoft Synthesizer".encode_utf16().enumerate() {
        ctx.mem
            .write_u16(at + 0x34 + (i as u32) * 2, ch)
            .map_err(Stop::Fault)?;
    }
    Ok(S_OK)
}

fn dm_create_port(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    let out = args[2];
    if out == 0 {
        return Ok(E_POINTER);
    }
    let port = com::create(ctx, &DIRECT_MUSIC_PORT, ComState::None).map_err(Stop::Fault)?;
    ctx.mem.write_u32(out, port).map_err(Stop::Fault)?;
    ctx.log.line("dmusic: created software synthesizer port");
    Ok(S_OK)
}

fn port_set_direct_sound(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    let buf = args[1];
    ctx.state.dmusic.bound_dsound_buffer = if buf != 0 {
        ctx.state.com.identity(buf)
    } else {
        0
    };
    Ok(S_OK)
}

fn port_get_format(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    const WFX_SIZE: u32 = 18;
    const BUF_SIZE: u32 = RATE * 4;
    let (wfx_ptr, wfx_sz_ptr, buf_sz_ptr) = (args[0], args[1], args[2]);
    if wfx_sz_ptr == 0 {
        return Ok(E_POINTER);
    }
    let avail = ctx.mem.read_u32(wfx_sz_ptr).map_err(Stop::Fault)?;
    ctx.mem
        .write_u32(wfx_sz_ptr, WFX_SIZE)
        .map_err(Stop::Fault)?;
    if buf_sz_ptr != 0 {
        ctx.mem
            .write_u32(buf_sz_ptr, BUF_SIZE)
            .map_err(Stop::Fault)?;
    }
    if wfx_ptr != 0 {
        let mut wfx = [0u8; 18];
        wfx[0..2].copy_from_slice(&1u16.to_le_bytes()); // WAVE_FORMAT_PCM
        wfx[2..4].copy_from_slice(&2u16.to_le_bytes()); // stereo
        wfx[4..8].copy_from_slice(&RATE.to_le_bytes());
        wfx[8..12].copy_from_slice(&(RATE * 4).to_le_bytes());
        wfx[12..14].copy_from_slice(&4u16.to_le_bytes());
        wfx[14..16].copy_from_slice(&16u16.to_le_bytes());
        wfx[16..18].copy_from_slice(&0u16.to_le_bytes());
        let to_write = usize::try_from(avail.min(WFX_SIZE)).unwrap_or(0);
        if to_write > 0 {
            ctx.mem
                .write(wfx_ptr, &wfx[..to_write])
                .map_err(Stop::Fault)?;
        }
    }
    Ok(S_OK)
}

// ---------------------------------------------------------------------------
// IDirectMusicPerformance methods
// ---------------------------------------------------------------------------

fn perf_init(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    let pp_dm = args[0];
    if pp_dm != 0 {
        let existing = ctx.mem.read_u32(pp_dm).map_err(Stop::Fault)?;
        if existing == 0 {
            let dm = com::create(ctx, &DIRECT_MUSIC, ComState::None).map_err(Stop::Fault)?;
            ctx.mem.write_u32(pp_dm, dm).map_err(Stop::Fault)?;
        }
    }
    ctx.log.line("dmusic: performance initialized");
    Ok(S_OK)
}

fn perf_play_segment(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    let (seg_ptr, flags, out_state) = (args[0], args[1], args[4]);
    if seg_ptr == 0 {
        return Ok(E_POINTER);
    }
    let seg_id = ctx.state.com.identity(seg_ptr);
    let now_nanos = ctx.declared_millis().saturating_mul(1_000_000);
    let seg_name = ctx
        .state
        .dmusic
        .segments
        .get(&seg_id)
        .map(|s| s.name.clone())
        .unwrap_or_default();
    let event =
        ctx.state
            .dmusic
            .play_segment(seg_id, flags, now_nanos, &mut ctx.state.mixer, &*ctx.mem);
    if let Some(h) = event {
        let _ = super::kernel32::signal_event(ctx.state, h);
    }
    if out_state != 0 {
        let state_obj =
            com::create(ctx, &DIRECT_MUSIC_SEGMENT_STATE, ComState::None).map_err(Stop::Fault)?;
        let state_id = ctx.state.com.identity(state_obj);
        ctx.state.dmusic.segment_states.insert(state_id, seg_id);
        ctx.mem
            .write_u32(out_state, state_obj)
            .map_err(Stop::Fault)?;
    }
    ctx.log.line(&format!(
        "dmusic: PlaySegment {seg_name:?} flags={flags:#x}"
    ));
    Ok(S_OK)
}

fn perf_stop(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    // Stop(pSegment, pSegmentState, mtTime, dwFlags)
    let filter_seg = if args[0] != 0 {
        Some(ctx.state.com.identity(args[0]))
    } else if args[1] != 0 {
        let state_id = ctx.state.com.identity(args[1]);
        let Some(&seg_id) = ctx.state.dmusic.segment_states.get(&state_id) else {
            return Ok(S_OK);
        };
        Some(seg_id)
    } else {
        None
    };
    let now_nanos = ctx.declared_millis().saturating_mul(1_000_000);
    let event = ctx
        .state
        .dmusic
        .stop_playback(filter_seg, now_nanos, &mut ctx.state.mixer);
    if let Some(h) = event {
        let _ = super::kernel32::signal_event(ctx.state, h);
    }
    Ok(S_OK)
}

fn perf_free_pmsg(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    if args[0] != 0 {
        ctx.state.heap.free(args[0]);
    }
    Ok(S_OK)
}

fn perf_get_time(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    // GetTime(REFERENCE_TIME *prtNow, MUSIC_TIME *pmtNow).
    let now_nanos = ctx.declared_millis().saturating_mul(1_000_000);
    let rt_now = ctx.declared_millis().saturating_mul(10_000);
    let mt_now = ctx
        .state
        .dmusic
        .playing
        .as_ref()
        .map_or(0, |p| p.current_tick(now_nanos));
    if args[0] != 0 {
        ctx.mem
            .write(args[0], &rt_now.to_le_bytes())
            .map_err(Stop::Fault)?;
    }
    if args[1] != 0 {
        ctx.mem.write_u32(args[1], mt_now).map_err(Stop::Fault)?;
    }
    Ok(S_OK)
}

fn perf_alloc_pmsg(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    // AllocPMsg(ULONG cb, DMUS_PMSG **ppPMSG).
    let (cb, out) = (args[0], args[1]);
    if out == 0 {
        return Ok(E_POINTER);
    }
    let size = cb.max(4);
    let ptr = ctx.state.heap.alloc(size);
    if ptr == 0 {
        return Ok(0x8007_000e); // E_OUTOFMEMORY
    }
    ctx.mem
        .slice_mut(ptr, size as usize)
        .map_err(Stop::Fault)?
        .fill(0);
    ctx.mem.write_u32(ptr, cb).map_err(Stop::Fault)?;
    ctx.mem.write_u32(out, ptr).map_err(Stop::Fault)?;
    Ok(S_OK)
}

fn perf_send_pmsg(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    // SendPMsg(DMUS_PMSG *pPMSG).
    const DMUS_PMSGT_TEMPO: u32 = 4;
    let ptr = args[0];
    if ptr == 0 {
        return Ok(E_POINTER);
    }
    let dw_size = ctx.mem.read_u32(ptr).map_err(Stop::Fault)?;
    let Some(type_at) = ptr.checked_add(0x28) else {
        return Ok(E_INVALIDARG);
    };
    let msg_type = ctx.mem.read_u32(type_at).map_err(Stop::Fault)?;
    if msg_type != DMUS_PMSGT_TEMPO {
        return Err(Stop::NotWritten {
            what: format!("IDirectMusicPerformance::SendPMsg: dwType {msg_type}"),
            caller: 0,
        });
    }
    if dw_size >= 0x40 {
        let Some(tempo_at) = ptr.checked_add(0x38) else {
            return Ok(E_INVALIDARG);
        };
        let raw = ctx.mem.slice(tempo_at, 8).map_err(Stop::Fault)?;
        let tempo = f64::from_le_bytes([
            raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
        ]);
        if tempo.is_finite() && tempo > 0.0 {
            let millibpm = (tempo * 1000.0).clamp(1_000.0, 1_000_000.0) as u32;
            let now_nanos = ctx.declared_millis().saturating_mul(1_000_000);
            if let Some(playing) = ctx.state.dmusic.playing.as_mut() {
                playing.anchor_tick = playing.current_tick(now_nanos);
                playing.anchor_nanos = now_nanos;
                playing.millibpm = millibpm;
            }
        }
    }
    ctx.state.heap.free(ptr);
    Ok(S_OK)
}

const GUID_TEMPO_PARAM: &str = "d2ac28a5-b39b-11d1-8704-00600893b1bd";
const GUID_DISABLE_TEMPO: &str = "45fc707d-1db4-11d2-bcac-00a0c922e6eb";

fn perf_get_param(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    // GetParam(rguidType, dwGroupBits, dwIndex, mtTime, pmtNext, pParam).
    if args[0] == 0 || args[5] == 0 {
        return Ok(E_POINTER);
    }
    let guid = iid_text(&read_iid(ctx, args[0])?);
    if guid == GUID_TEMPO_PARAM {
        let millibpm = ctx
            .state
            .dmusic
            .playing
            .as_ref()
            .map_or(120_000, |p| p.millibpm);
        let tempo = f64::from(millibpm) / 1000.0;
        if args[4] != 0 {
            ctx.mem.write_u32(args[4], 0).map_err(Stop::Fault)?;
        }
        ctx.mem.write_u32(args[5], 0).map_err(Stop::Fault)?;
        ctx.mem.write_u32(args[5] + 4, 0).map_err(Stop::Fault)?;
        ctx.mem
            .write(args[5] + 8, &tempo.to_le_bytes())
            .map_err(Stop::Fault)?;
        return Ok(S_OK);
    }
    Err(Stop::NotWritten {
        what: format!("IDirectMusicPerformance::GetParam: {guid}"),
        caller: 0,
    })
}

fn perf_set_notification_handle(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    let handle = args[0];
    ctx.state.dmusic.notify_event = handle;
    if handle != 0 && !ctx.state.dmusic.notifications.is_empty() {
        let _ = super::kernel32::signal_event(ctx.state, handle);
    }
    Ok(S_OK)
}

fn perf_get_notification_pmsg(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    let out = args[0];
    if out == 0 {
        return Ok(E_POINTER);
    }
    let Some(notif) = ctx.state.dmusic.notifications.pop_front() else {
        ctx.mem.write_u32(out, 0).map_err(Stop::Fault)?;
        return Ok(S_FALSE);
    };
    let at = ctx.state.heap.alloc(DMUS_NOTIFICATION_PMSG_SIZE);
    if at == 0 {
        ctx.mem.write_u32(out, 0).map_err(Stop::Fault)?;
        return Ok(E_OUTOFMEMORY);
    }
    // 32-bit x86 MSVC pack(8) layout of DMUS_NOTIFICATION_PMSG (dmusici.h):
    // +0x00 dwSize, +0x04 pad, +0x08 rtTime(8), +0x10 mtTime(4), +0x14 dwFlags(4),
    // +0x28 dwType(4), +0x38 guidNotificationType(16), +0x48 dwNotificationOption(4),
    // +0x4c dwField1(4), +0x50 dwField2(4).
    let mut buf = [0u8; DMUS_NOTIFICATION_PMSG_SIZE as usize];
    buf[0x00..0x04].copy_from_slice(&DMUS_NOTIFICATION_PMSG_SIZE.to_le_bytes());
    buf[0x08..0x10].copy_from_slice(&notif.ref_time.to_le_bytes());
    buf[0x10..0x14].copy_from_slice(&notif.music_time.to_le_bytes());
    buf[0x14..0x18].copy_from_slice(&DMUS_PMSGF_BOTH_TIMES.to_le_bytes());
    buf[0x28..0x2c].copy_from_slice(&DMUS_PMSGT_NOTIFICATION.to_le_bytes());
    buf[0x38..0x48].copy_from_slice(&notif.guid_type);
    buf[0x48..0x4c].copy_from_slice(&notif.option.to_le_bytes());
    buf[0x4c..0x50].copy_from_slice(&notif.field1.to_le_bytes());
    buf[0x50..0x54].copy_from_slice(&notif.field2.to_le_bytes());
    ctx.mem.write(at, &buf).map_err(Stop::Fault)?;
    ctx.mem.write_u32(out, at).map_err(Stop::Fault)?;
    Ok(S_OK)
}

fn set_notification_type(ctx: &mut Ctx<'_>, args: &[u32], enabled: bool) -> Result<u32, Stop> {
    if args[0] == 0 {
        return Ok(E_POINTER);
    }
    let guid = read_iid(ctx, args[0])?;
    if guid == GUID_NOTIFICATION_SEGMENT_BYTES {
        ctx.state.dmusic.notify_segment = enabled;
        Ok(S_OK)
    } else if guid == GUID_NOTIFICATION_MEASUREANDBEAT_BYTES {
        ctx.state.dmusic.notify_measure_beat = enabled;
        Ok(S_OK)
    } else {
        Err(Stop::NotWritten {
            what: format!(
                "IDirectMusicPerformance notification type {}",
                iid_text(&guid)
            ),
            caller: 0,
        })
    }
}

fn perf_get_global_param(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 || args[1] == 0 {
        return Ok(E_POINTER);
    }
    let guid = iid_text(&read_iid(ctx, args[0])?);
    let size = args[2];
    if guid == GUID_PERF_MASTER_GROOVE_LEVEL {
        if size < 1 {
            return Ok(E_INVALIDARG);
        }
        ctx.mem
            .write_u8(args[1], ctx.state.dmusic.master_groove_offset as u8)
            .map_err(Stop::Fault)?;
        Ok(S_OK)
    } else if guid == GUID_PERF_MASTER_VOLUME || guid == GUID_PERF_MASTER_VOLUME_ALT {
        if size < 4 {
            return Ok(E_INVALIDARG);
        }
        ctx.mem
            .write_u32(args[1], ctx.state.dmusic.master_volume as u32)
            .map_err(Stop::Fault)?;
        Ok(S_OK)
    } else if guid == GUID_PERF_AUTO_DOWNLOAD {
        if size < 4 {
            return Ok(E_INVALIDARG);
        }
        ctx.mem
            .write_u32(args[1], u32::from(ctx.state.dmusic.auto_download))
            .map_err(Stop::Fault)?;
        Ok(S_OK)
    } else {
        Err(Stop::NotWritten {
            what: format!("IDirectMusicPerformance::GetGlobalParam: {guid}"),
            caller: 0,
        })
    }
}

fn perf_set_global_param(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 || args[1] == 0 {
        return Ok(E_POINTER);
    }
    let guid = iid_text(&read_iid(ctx, args[0])?);
    let size = args[2];
    if guid == GUID_PERF_MASTER_GROOVE_LEVEL {
        if size < 1 {
            return Ok(E_INVALIDARG);
        }
        let raw = ctx.mem.read_u8(args[1]).map_err(Stop::Fault)?;
        ctx.state.dmusic.master_groove_offset = raw as i8;
        Ok(S_OK)
    } else if guid == GUID_PERF_MASTER_VOLUME || guid == GUID_PERF_MASTER_VOLUME_ALT {
        if size < 4 {
            return Ok(E_INVALIDARG);
        }
        let vol = ctx.mem.read_u32(args[1]).map_err(Stop::Fault)? as i32;
        ctx.state.dmusic.master_volume = vol;
        let now_nanos = ctx.declared_millis().saturating_mul(1_000_000);
        ctx.state.mixer.midi_volume(
            now_nanos,
            &*ctx.mem,
            dsound_volume_to_synth_attenuation(vol),
        );
        Ok(S_OK)
    } else if guid == GUID_PERF_AUTO_DOWNLOAD {
        if size < 4 {
            return Ok(E_INVALIDARG);
        }
        ctx.state.dmusic.auto_download = ctx.mem.read_u32(args[1]).map_err(Stop::Fault)? != 0;
        Ok(S_OK)
    } else {
        Err(Stop::NotWritten {
            what: format!("IDirectMusicPerformance::SetGlobalParam: {guid}"),
            caller: 0,
        })
    }
}

fn perf_close_down(ctx: &mut Ctx<'_>, _this: u32, _args: &[u32]) -> Result<u32, Stop> {
    let now_nanos = ctx.declared_millis().saturating_mul(1_000_000);
    ctx.state
        .dmusic
        .stop_playback(None, now_nanos, &mut ctx.state.mixer);
    ctx.state.dmusic.notify_event = 0;
    ctx.state.dmusic.notifications.clear();
    Ok(S_OK)
}

// ---------------------------------------------------------------------------
// IDirectMusicLoader methods
// ---------------------------------------------------------------------------

fn search_dir(ctx: &Ctx<'_>, class: &str) -> String {
    ctx.state
        .dmusic
        .search_dirs
        .get(class)
        .or_else(|| ctx.state.dmusic.search_dirs.get(GUID_ALL_TYPES))
        .cloned()
        .unwrap_or_else(|| ctx.state.current_directory.clone())
}

fn loader_set_search_directory(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 {
        return Ok(E_POINTER);
    }
    let class = iid_text(&read_iid(ctx, args[0])?);
    let path = if args[1] != 0 {
        ctx.wide_string(args[1]).map_err(Stop::Fault)?
    } else {
        String::new()
    };
    let abs = if path.is_empty() {
        ctx.state.current_directory.clone()
    } else {
        ctx.absolute(&path)
    };
    ctx.state
        .dmusic
        .search_dirs
        .insert(class.clone(), abs.clone());
    ctx.log
        .line(&format!("dmusic: SetSearchDirectory {class} -> {abs}"));
    Ok(S_OK)
}

fn loader_scan_directory(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 || args[1] == 0 {
        return Ok(E_POINTER);
    }
    let class_bytes = read_iid(ctx, args[0])?;
    let class = iid_text(&class_bytes);
    let ext = ctx.wide_string(args[1]).map_err(Stop::Fault)?;
    let ext_clean = ext.trim_start_matches(['*', '.']);
    let dir = search_dir(ctx, &class);

    let pattern = if ext_clean.is_empty() {
        "*".to_owned()
    } else {
        format!("*.{ext_clean}")
    };
    let matched = ctx.tree.matching(&dir, &pattern);
    let mut added = 0usize;
    let bucket = ctx.state.dmusic.scanned.entry(class.clone()).or_default();
    for (filename, _size) in matched {
        let full_path = join_guest_path(&dir, &filename);
        if bucket
            .iter()
            .any(|e| e.full_path.eq_ignore_ascii_case(&full_path))
        {
            added += 1;
            continue;
        }
        let stem = filename
            .rsplit_once('.')
            .map_or(filename.as_str(), |(s, _)| s)
            .to_owned();
        let (object_guid, name) = match ctx.tree.read(&full_path) {
            Some(bytes) => peek_riff_identity(&bytes).unwrap_or(([0u8; 16], stem)),
            None => ([0u8; 16], stem),
        };
        bucket.push(ScannedObject {
            class_guid: class_bytes,
            object_guid,
            name,
            filename,
            full_path,
        });
        added += 1;
    }
    ctx.log.line(&format!(
        "dmusic: ScanDirectory {class} {pattern} in {dir} -> {added} files"
    ));
    Ok(if added > 0 { S_OK } else { S_FALSE })
}

fn loader_enum_object(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 || args[2] == 0 {
        return Ok(E_POINTER);
    }
    let class = iid_text(&read_iid(ctx, args[0])?);
    let index = args[1] as usize;
    let desc_at = args[2];
    let Some(entry) = ctx
        .state
        .dmusic
        .scanned
        .get(&class)
        .and_then(|v| v.get(index))
        .cloned()
    else {
        return Ok(S_FALSE);
    };

    let mut desc = [0u8; 0x350];
    desc[0x00..0x04].copy_from_slice(&0x350u32.to_le_bytes());
    let mut valid = DMUS_OBJ_CLASS | DMUS_OBJ_NAME | DMUS_OBJ_FILENAME | DMUS_OBJ_FULLPATH;
    if entry.object_guid != [0u8; 16] {
        valid |= DMUS_OBJ_OBJECT;
    }
    desc[0x04..0x08].copy_from_slice(&valid.to_le_bytes());
    desc[0x08..0x18].copy_from_slice(&entry.object_guid);
    desc[0x18..0x28].copy_from_slice(&entry.class_guid);
    write_wide_fixed(&mut desc[0x38..0xb8], &entry.name);
    write_wide_fixed(&mut desc[0x138..0x340], &entry.full_path);
    ctx.mem.write(desc_at, &desc).map_err(Stop::Fault)?;
    Ok(S_OK)
}

fn loader_get_object(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    let (desc_at, riid_at, out_at) = (args[0], args[1], args[2]);
    if desc_at == 0 || riid_at == 0 || out_at == 0 {
        return Ok(E_POINTER);
    }
    ctx.mem.write_u32(out_at, 0).map_err(Stop::Fault)?;

    let valid = ctx.mem.read_u32(desc_at + 0x04).map_err(Stop::Fault)?;
    let obj_guid = if (valid & DMUS_OBJ_OBJECT) != 0 {
        read_iid(ctx, desc_at + 0x08)?
    } else {
        [0u8; 16]
    };
    let class_str = if (valid & DMUS_OBJ_CLASS) != 0 {
        iid_text(&read_iid(ctx, desc_at + 0x18)?)
    } else {
        String::new()
    };
    let riid_str = iid_text(&read_iid(ctx, riid_at)?);

    let desc_name = if (valid & DMUS_OBJ_NAME) != 0 {
        ctx.wide_string(desc_at + 0x38).map_err(Stop::Fault)?
    } else {
        String::new()
    };
    let desc_file = if (valid & DMUS_OBJ_FILENAME) != 0 {
        ctx.wide_string(desc_at + 0x138).map_err(Stop::Fault)?
    } else {
        String::new()
    };

    let (bytes, source_path, filename): (Vec<u8>, Option<String>, String) =
        if (valid & DMUS_OBJ_MEMORY) != 0 {
            let len_lo = ctx.mem.read_u32(desc_at + 0x340).map_err(Stop::Fault)?;
            let len_hi = ctx.mem.read_u32(desc_at + 0x344).map_err(Stop::Fault)?;
            let mem_ptr = ctx.mem.read_u32(desc_at + 0x348).map_err(Stop::Fault)?;
            if mem_ptr == 0 || len_hi != 0 || len_lo == 0 {
                return Ok(E_INVALIDARG);
            }
            let slice = ctx
                .mem
                .slice(mem_ptr, len_lo as usize)
                .map_err(Stop::Fault)?;
            (slice.to_vec(), None, desc_file.clone())
        } else {
            let resolved =
                resolve_loader_file(ctx, &class_str, valid, obj_guid, &desc_name, &desc_file);
            let Some((full_path, fname)) = resolved else {
                return Ok(DMUS_E_LOADER_OBJECTNOTFOUND);
            };
            let Some(data) = ctx.tree.read(&full_path) else {
                return Ok(DMUS_E_LOADER_FAILEDOPEN);
            };
            (data, Some(full_path), fname)
        };

    match class_str.as_str() {
        CLSID_DM_SEGMENT => {
            if riid_str != IID_DM_SEGMENT && riid_str != IID_IUNKNOWN {
                return Ok(E_NOINTERFACE);
            }
            let Ok(mut seg) = parse_segment(&bytes) else {
                return Ok(DMUS_E_LOADER_FAILEDOPEN);
            };
            if seg.name.is_empty() && !desc_name.is_empty() {
                seg.name = desc_name;
            }
            auto_load_segment_styles(ctx, &seg, source_path.as_deref());
            let obj =
                com::create(ctx, &DIRECT_MUSIC_SEGMENT, ComState::None).map_err(Stop::Fault)?;
            ctx.state.dmusic.segments.insert(obj, seg);
            ctx.mem.write_u32(out_at, obj).map_err(Stop::Fault)?;
            Ok(S_OK)
        }
        CLSID_DM_STYLE => {
            if riid_str != IID_DM_STYLE && riid_str != IID_IUNKNOWN {
                return Ok(E_NOINTERFACE);
            }
            let Ok(style) = parse_style(&bytes) else {
                return Ok(DMUS_E_LOADER_FAILEDOPEN);
            };
            let guid = if style.guid != [0u8; 16] {
                style.guid
            } else {
                obj_guid
            };
            let name = if !style.name.is_empty() {
                style.name.clone()
            } else {
                desc_name
            };
            let obj = com::create(ctx, &DIRECT_MUSIC_STYLE, ComState::None).map_err(Stop::Fault)?;
            let raw_memory = if source_path.is_none() {
                bytes
            } else {
                Vec::new()
            };
            ctx.state.dmusic.styles.insert(
                obj,
                LoadedStyle {
                    guid,
                    name,
                    filename,
                    source_path,
                    raw_memory,
                    parsed: Some(style),
                },
            );
            ctx.mem.write_u32(out_at, obj).map_err(Stop::Fault)?;
            Ok(S_OK)
        }
        CLSID_DM_BAND => {
            if riid_str != IID_DM_BAND && riid_str != IID_IUNKNOWN {
                return Ok(E_NOINTERFACE);
            }
            if parse_band(&bytes).is_err() {
                return Ok(DMUS_E_LOADER_FAILEDOPEN);
            }
            let obj = com::create(ctx, &DIRECT_MUSIC_BAND, ComState::None).map_err(Stop::Fault)?;
            ctx.mem.write_u32(out_at, obj).map_err(Stop::Fault)?;
            Ok(S_OK)
        }
        CLSID_DM_COLLECTION => {
            if riid_str != IID_DM_COLLECTION && riid_str != IID_IUNKNOWN {
                return Ok(E_NOINTERFACE);
            }
            let Ok(bank) = dls::Bank::parse(&bytes) else {
                return Ok(DMUS_E_LOADER_FAILEDOPEN);
            };
            let obj =
                com::create(ctx, &DIRECT_MUSIC_COLLECTION, ComState::None).map_err(Stop::Fault)?;
            let raw_memory = if source_path.is_none() {
                bytes
            } else {
                Vec::new()
            };
            ctx.log.line(&format!(
                "dmusic: loaded DLS collection {:?} ({} instruments, {} waves)",
                filename,
                bank.instruments.len(),
                bank.waves.len()
            ));
            ctx.state.dmusic.collections.insert(
                obj,
                LoadedCollection {
                    source_path,
                    raw_memory,
                    parsed: Some(bank),
                },
            );
            ctx.mem.write_u32(out_at, obj).map_err(Stop::Fault)?;
            Ok(S_OK)
        }
        _ => Ok(DMUS_E_LOADER_OBJECTNOTFOUND),
    }
}

fn resolve_loader_file(
    ctx: &Ctx<'_>,
    class_str: &str,
    valid: u32,
    obj_guid: [u8; 16],
    name: &str,
    file: &str,
) -> Option<(String, String)> {
    if (valid & DMUS_OBJ_FILENAME) != 0 && !file.is_empty() {
        let fname = basename(file).to_owned();
        if (valid & DMUS_OBJ_FULLPATH) != 0 || file.contains(':') {
            return Some((file.to_owned(), fname));
        }
        return Some((join_guest_path(&search_dir(ctx, class_str), file), fname));
    }

    if let Some(list) = ctx.state.dmusic.scanned.get(class_str) {
        if (valid & DMUS_OBJ_OBJECT) != 0 && obj_guid != [0u8; 16] {
            if let Some(e) = list.iter().find(|e| e.object_guid == obj_guid) {
                return Some((e.full_path.clone(), e.filename.clone()));
            }
        }
        if (valid & DMUS_OBJ_NAME) != 0 && !name.is_empty() {
            if let Some(e) = list.iter().find(|e| e.name.eq_ignore_ascii_case(name)) {
                return Some((e.full_path.clone(), e.filename.clone()));
            }
        }
    }
    None
}

fn join_guest_path(dir: &str, file: &str) -> String {
    let d = dir.trim_end_matches(['\\', '/']);
    let f = file.trim_start_matches(['\\', '/']);
    if d.is_empty() {
        f.to_owned()
    } else {
        format!("{d}\\{f}")
    }
}

fn basename(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

fn write_wide_fixed(dst: &mut [u8], s: &str) {
    let max = (dst.len() / 2).saturating_sub(1);
    for (slot, unit) in dst
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .take(max)
        .zip(s.encode_utf16())
    {
        *slot = unit.to_le_bytes();
    }
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once(['\\', '/']).map_or("", |(dir, _)| dir)
}

/// Auto-load any `.sty` files referenced by a segment's style track (`LIST:DMRF`)
/// that are not yet loaded, without allocating guest COM pointers so titles
/// that explicitly scan and load styles see zero heap perturbation.
fn auto_load_segment_styles(ctx: &mut Ctx<'_>, seg: &Segment, seg_source_path: Option<&str>) {
    let seg_dir = seg_source_path.map(parent_dir).unwrap_or("");
    let style_dir = search_dir(ctx, CLSID_DM_STYLE);
    for sref in &seg.styles {
        if ctx.state.dmusic.find_style(sref).is_some() {
            continue;
        }
        let mut candidates = Vec::new();
        if !sref.file.is_empty() {
            let rel = if sref.file.contains(':') {
                candidates.push(sref.file.clone());
                basename(&sref.file)
            } else {
                sref.file.as_str()
            };
            if !seg_dir.is_empty() {
                candidates.push(join_guest_path(seg_dir, rel));
            }
            if !style_dir.is_empty() {
                candidates.push(join_guest_path(&style_dir, rel));
            }
        }
        if !sref.name.is_empty() {
            let named = format!("{}.sty", sref.name);
            if !seg_dir.is_empty() {
                candidates.push(join_guest_path(seg_dir, &named));
            }
            if !style_dir.is_empty() {
                candidates.push(join_guest_path(&style_dir, &named));
            }
        }
        if let Some(scanned) = ctx.state.dmusic.scanned.get(CLSID_DM_STYLE) {
            if let Some(entry) = scanned.iter().find(|e| {
                (sref.guid != [0u8; 16] && e.object_guid == sref.guid)
                    || (!sref.name.is_empty() && e.name.eq_ignore_ascii_case(&sref.name))
                    || (!sref.file.is_empty() && e.filename.eq_ignore_ascii_case(&sref.file))
            }) {
                candidates.push(entry.full_path.clone());
            }
        }

        for path in candidates {
            let Some(bytes) = ctx.tree.read(&path) else {
                continue;
            };
            let Ok(style) = parse_style(&bytes) else {
                continue;
            };
            let guid = if style.guid != [0u8; 16] {
                style.guid
            } else {
                sref.guid
            };
            let name = if !style.name.is_empty() {
                style.name.clone()
            } else {
                sref.name.clone()
            };
            let filename = basename(&path).to_owned();
            let id = ctx.state.dmusic.next_auto_style_id.wrapping_add(1).max(1);
            ctx.state.dmusic.next_auto_style_id = id;
            ctx.state.dmusic.styles.insert(
                id,
                LoadedStyle {
                    guid,
                    name,
                    filename,
                    source_path: Some(path),
                    raw_memory: Vec::new(),
                    parsed: Some(style),
                },
            );
            break;
        }
    }
}

fn peek_riff_identity(bytes: &[u8]) -> Option<([u8; 16], String)> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" {
        return None;
    }
    match &bytes[8..12] {
        b"DMST" => parse_style(bytes).ok().map(|s| (s.guid, s.name)),
        b"DMSG" => parse_segment(bytes).ok().map(|s| (s.guid, s.name)),
        b"DMBD" => parse_band(bytes).ok().map(|b| (b.guid, b.name)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// IDirectMusicSegment methods
// ---------------------------------------------------------------------------

fn seg_get_length(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 {
        return Ok(E_POINTER);
    }
    let id = ctx.state.com.identity(this);
    let len = ctx.state.dmusic.segments.get(&id).map_or(0, |s| s.length);
    ctx.mem.write_u32(args[0], len).map_err(Stop::Fault)?;
    Ok(S_OK)
}

fn seg_set_length(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    let id = ctx.state.com.identity(this);
    if let Some(seg) = ctx.state.dmusic.segments.get_mut(&id) {
        seg.length = args[0];
    }
    Ok(S_OK)
}

fn seg_get_repeats(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 {
        return Ok(E_POINTER);
    }
    let id = ctx.state.com.identity(this);
    let rep = ctx.state.dmusic.segments.get(&id).map_or(0, |s| s.repeats);
    ctx.mem.write_u32(args[0], rep).map_err(Stop::Fault)?;
    Ok(S_OK)
}

fn seg_set_repeats(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    let id = ctx.state.com.identity(this);
    if let Some(seg) = ctx.state.dmusic.segments.get_mut(&id) {
        seg.repeats = args[0];
    }
    Ok(S_OK)
}

fn seg_set_loop_points(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    let id = ctx.state.com.identity(this);
    if let Some(seg) = ctx.state.dmusic.segments.get_mut(&id) {
        seg.loop_start = args[0];
        seg.loop_end = args[1];
    }
    Ok(S_OK)
}

fn seg_get_loop_points(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    let id = ctx.state.com.identity(this);
    let (start, end) = ctx
        .state
        .dmusic
        .segments
        .get(&id)
        .map_or((0, 0), |s| (s.loop_start, s.loop_end));
    if args[0] != 0 {
        ctx.mem.write_u32(args[0], start).map_err(Stop::Fault)?;
    }
    if args[1] != 0 {
        ctx.mem.write_u32(args[1], end).map_err(Stop::Fault)?;
    }
    Ok(S_OK)
}

fn seg_state_get_seek(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    if args[0] == 0 {
        return Ok(E_POINTER);
    }
    let state_id = ctx.state.com.identity(this);
    let seg_id = ctx
        .state
        .dmusic
        .segment_states
        .get(&state_id)
        .copied()
        .unwrap_or(0);
    let now_nanos = ctx.declared_millis().saturating_mul(1_000_000);
    let seek = ctx
        .state
        .dmusic
        .playing
        .as_ref()
        .filter(|p| p.seg_id == seg_id)
        .map_or(0, |p| p.current_tick(now_nanos));
    ctx.mem.write_u32(args[0], seek).map_err(Stop::Fault)?;
    Ok(S_OK)
}

fn seg_set_param(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    // SetParam(rguidType, dwGroupBits, dwIndex, mtTime, pParam)
    if args[0] == 0 {
        return Ok(E_POINTER);
    }
    let seg_id = ctx.state.com.identity(this);
    let guid = iid_text(&read_iid(ctx, args[0])?);
    let p_param = args[4];

    if guid == GUID_CONNECT_TO_DLS_COLLECTION {
        if p_param == 0 {
            ctx.state.dmusic.segment_collections.remove(&seg_id);
        } else {
            let coll_id = ctx.state.com.identity(p_param);
            if !ctx.state.dmusic.collections.contains_key(&coll_id) {
                return Ok(E_INVALIDARG);
            }
            ctx.state.dmusic.segment_collections.insert(seg_id, coll_id);
        }
        return Ok(S_OK);
    }
    if guid == GUID_DOWNLOAD {
        if (ctx.state.dmusic.playing.is_none() || !ctx.state.mixer.midi_out())
            && ctx.state.dmusic.needs_bank_switch(seg_id, &ctx.state.mixer)
        {
            let now_nanos = ctx.declared_millis().saturating_mul(1_000_000);
            ctx.state.mixer.catch_up(now_nanos, &*ctx.mem);
            ctx.state
                .dmusic
                .bind_segment_collection(seg_id, &mut ctx.state.mixer);
        }
        return Ok(S_OK);
    }
    if guid == GUID_UNLOAD {
        return Ok(S_OK);
    }
    if guid == GUID_DISABLE_TEMPO {
        if let Some(seg) = ctx.state.dmusic.segments.get_mut(&seg_id) {
            seg.tempo_disabled = true;
        }
        return Ok(S_OK);
    }
    Err(Stop::NotWritten {
        what: format!("IDirectMusicSegment::SetParam: {guid}"),
        caller: 0,
    })
}

// ---------------------------------------------------------------------------
// LLSNAP v2 Snap implementations (exhaustive destructuring)
// ---------------------------------------------------------------------------

impl Snap for ScannedObject {
    fn snap(&mut self, v: &mut dyn Visitor) {
        let Self {
            class_guid,
            object_guid,
            name,
            filename,
            full_path,
        } = self;
        v.bytes(class_guid);
        v.bytes(object_guid);
        v.string(name);
        v.string(filename);
        v.string(full_path);
    }
}

impl Snap for LoadedStyle {
    fn snap(&mut self, v: &mut dyn Visitor) {
        let Self {
            guid,
            name,
            filename,
            source_path,
            raw_memory,
            parsed,
        } = self;
        v.bytes(guid);
        v.string(name);
        v.string(filename);
        snap_option(v, source_path, |p, v| v.string(p));
        v.byte_vec(raw_memory);
        if v.is_reading() {
            *parsed = None;
        }
    }
}

impl Snap for LoadedCollection {
    fn snap(&mut self, v: &mut dyn Visitor) {
        let Self {
            source_path,
            raw_memory,
            parsed,
        } = self;
        snap_option(v, source_path, |p, v| v.string(p));
        v.byte_vec(raw_memory);
        if v.is_reading() {
            *parsed = None;
        }
    }
}

impl Snap for Notification {
    fn snap(&mut self, v: &mut dyn Visitor) {
        let Self {
            guid_type,
            option,
            field1,
            field2,
            music_time,
            ref_time,
        } = self;
        v.bytes(guid_type);
        v.u32(option);
        v.u32(field1);
        v.u32(field2);
        v.u32(music_time);
        v.u64(ref_time);
    }
}

impl Snap for PlayingSegment {
    fn snap(&mut self, v: &mut dyn Visitor) {
        let Self {
            seg_id,
            anchor_nanos,
            anchor_tick,
            millibpm,
            next_measure_tick,
            next_beat_tick,
            measure_index,
            beat_index,
            repeats_left,
            almost_end_sent,
        } = self;
        v.u32(seg_id);
        v.u64(anchor_nanos);
        v.u32(anchor_tick);
        v.u32(millibpm);
        v.u32(next_measure_tick);
        v.u32(next_beat_tick);
        v.u32(measure_index);
        v.u32(beat_index);
        v.u32(repeats_left);
        v.bool(almost_end_sent);
    }
}

impl Snap for DirectMusic {
    fn snap(&mut self, v: &mut dyn Visitor) {
        let Self {
            search_dirs,
            scanned,
            segments,
            segment_states,
            styles,
            collections,
            segment_collections,
            active_collection,
            next_auto_style_id,
            notify_event,
            notify_segment,
            notify_measure_beat,
            notifications,
            bound_dsound_buffer,
            master_groove_offset,
            master_volume,
            auto_download,
            channel_transpose,
            playing,
            pending_segment,
            midi_queue,
            sounding,
        } = self;
        snap_btree_map(v, search_dirs, |k, v| v.string(k), |val, v| v.string(val));
        snap_btree_map(
            v,
            scanned,
            |k, v| v.string(k),
            |list, v| snap_vec(v, list, |item, v| item.snap(v)),
        );
        snap_btree_map(v, segments, |k, v| v.u32(k), |s, v| s.snap(v));
        snap_btree_map(v, segment_states, |k, v| v.u32(k), |s, v| v.u32(s));
        snap_btree_map(v, styles, |k, v| v.u32(k), |s, v| s.snap(v));
        snap_btree_map(v, collections, |k, v| v.u32(k), |c, v| c.snap(v));
        snap_btree_map(v, segment_collections, |k, v| v.u32(k), |c, v| v.u32(c));
        snap_option(v, active_collection, |id, v| v.u32(id));
        v.u32(next_auto_style_id);
        v.u32(notify_event);
        v.bool(notify_segment);
        v.bool(notify_measure_beat);
        snap_vec_deque(v, notifications, |n, v| n.snap(v));
        v.u32(bound_dsound_buffer);
        let mut groove_u8 = *master_groove_offset as u8;
        v.u8(&mut groove_u8);
        if v.is_reading() {
            *master_groove_offset = groove_u8 as i8;
        }
        v.i32(master_volume);
        v.bool(auto_download);
        for t in channel_transpose {
            v.i16(t);
        }
        snap_option(v, playing, |p, v| p.snap(v));
        snap_option(v, pending_segment, |id, v| v.u32(id));
        snap_vec_deque(v, midi_queue, |(t, m), v| {
            v.u64(t);
            v.u32(m);
        });
        for s in sounding {
            v.u128(s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dls::{tiny, Bank};
    use crate::dmusic::{
        self, Band, BandEvent, BandInstrument, StyleRef, TimeSig, DMUS_IO_INST_PATCH,
    };
    use crate::guest::Arena;
    use crate::host::headless::Headless;
    use crate::snap::{Reader, Writer};
    use crate::synth::Synth;
    use crate::win32::tests::with_test_ctx;

    const CLSID_PERF_BYTES: [u8; 16] = [
        0x81, 0x28, 0xac, 0xd2, 0x9b, 0xb3, 0xd1, 0x11, 0x87, 0x04, 0x00, 0x60, 0x08, 0x93, 0xb1,
        0xbd,
    ];
    const IID_PERF_BYTES: [u8; 16] = [
        0x03, 0x3d, 0xd4, 0x07, 0x23, 0x65, 0xd2, 0x11, 0x87, 0x1d, 0x00, 0x60, 0x08, 0x93, 0xb1,
        0xbd,
    ];

    #[test]
    fn dsound_volume_maps_linearly_to_synth_centibel_attenuation() {
        assert_eq!(dsound_volume_to_synth_attenuation(0), 0);
        assert_eq!(dsound_volume_to_synth_attenuation(-100), 10 << 16);
        assert_eq!(dsound_volume_to_synth_attenuation(-10_000), 1000 << 16);
        assert_eq!(dsound_volume_to_synth_attenuation(500), 0);
    }

    #[test]
    fn com_lifecycle_regdb_fallback_pmsg_pack8_and_dsound_volume_propagation() {
        use crate::title::Title;

        const BANKED: Title = Title {
            bank: &[Title::STUB.image],
            ..Title::STUB
        };

        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            let clsid_at = 0x1000u32;
            let iid_at = 0x1020u32;
            let out_at = 0x1040u32;
            ctx.mem.write(clsid_at, &CLSID_PERF_BYTES).unwrap();
            ctx.mem.write(iid_at, &IID_PERF_BYTES).unwrap();
            let co_create = crate::win32::find("ole32", "CoCreateInstance").unwrap();

            // 1. When a title declares an external GM bank and none is loaded,
            //    CoCreateInstance refuses with REGDB_E_CLASSNOTREG.
            ctx.title = &BANKED;
            ctx.mem.write_u32(out_at, 0xdead_beef).unwrap();
            let hr = (co_create.run)(ctx, &[clsid_at, 0, 3, iid_at, out_at]).unwrap();
            assert_eq!(hr, 0x8004_0154);
            assert_eq!(ctx.mem.read_u32(out_at).unwrap(), 0);
            ctx.title = &Title::STUB;

            // 2. With a DLS bank, CoCreateInstance instantiates IDirectMusicPerformance.
            let bank = Bank::parse(&tiny::bytes()).expect("tiny bank");
            ctx.state.mixer.open_synth(Synth::new(bank));
            let hr = (co_create.run)(ctx, &[clsid_at, 0, 3, iid_at, out_at]).unwrap();
            assert_eq!(hr, S_OK);
            let perf = ctx.mem.read_u32(out_at).unwrap();
            assert_eq!(
                ctx.state.com.interface_of(perf),
                Some("IDirectMusicPerformance")
            );

            // 3. Init -> CreatePort -> GetFormat -> SetDirectSound -> DSound SetVolume propagates.
            let dm_out = 0x1060u32;
            ctx.mem.write_u32(dm_out, 0).unwrap();
            assert_eq!(perf_init(ctx, perf, &[dm_out, 0, 0]).unwrap(), S_OK);
            let dm = ctx.mem.read_u32(dm_out).unwrap();
            let port_out = 0x1080u32;
            assert_eq!(dm_create_port(ctx, dm, &[0, 0, port_out, 0]).unwrap(), S_OK);
            let port = ctx.mem.read_u32(port_out).unwrap();

            let wfx_at = 0x10a0u32;
            let wfx_sz = 0x10c0u32;
            let buf_sz = 0x10c4u32;
            ctx.mem.write_u32(wfx_sz, 18).unwrap();
            assert_eq!(
                port_get_format(ctx, port, &[wfx_at, wfx_sz, buf_sz]).unwrap(),
                S_OK
            );
            assert_eq!(ctx.mem.read_u32(wfx_sz).unwrap(), 18);
            assert_eq!(ctx.mem.read_u32(buf_sz).unwrap(), RATE * 4);

            // Bind a DirectSound buffer and verify SetVolume propagates silence (-10000).
            let ds = crate::win32::dsound::make(ctx).unwrap();
            let dsbd = 0x1100u32;
            let mut desc = [0u8; 20];
            desc[0..4].copy_from_slice(&20u32.to_le_bytes());
            desc[4..8].copy_from_slice(&0x80u32.to_le_bytes()); // DSBCAPS_CTRLVOLUME
            desc[8..12].copy_from_slice(&(RATE * 4).to_le_bytes());
            desc[16..20].copy_from_slice(&wfx_at.to_le_bytes());
            ctx.mem.write(dsbd, &desc).unwrap();
            let dsbuf_out = 0x1120u32;
            let create_buf = crate::win32::com_method("IDirectSound", 3).unwrap();
            assert_eq!(
                (create_buf.run)(ctx, ds, &[dsbd, dsbuf_out, 0]).unwrap(),
                S_OK
            );
            let dsbuf = ctx.mem.read_u32(dsbuf_out).unwrap();
            assert_eq!(
                port_set_direct_sound(ctx, port, &[ds, dsbuf]).unwrap(),
                S_OK
            );
            assert!(ctx
                .state
                .dmusic
                .is_bound_dsound_buffer(ctx.state.com.identity(dsbuf)));

            let set_vol = crate::win32::com_method("IDirectSoundBuffer", 15).unwrap();
            assert_eq!(
                (set_vol.run)(ctx, dsbuf, &[(-10_000i32) as u32]).unwrap(),
                S_OK
            );

            // 4. Verify pack(8) DMUS_NOTIFICATION_PMSG offsets returned by GetNotificationPMsg.
            ctx.state.dmusic.notifications.push_back(Notification {
                guid_type: GUID_NOTIFICATION_SEGMENT_BYTES,
                option: DMUS_NOTIFICATION_SEGALMOSTEND,
                field1: 3,
                field2: 1,
                music_time: 3072,
                ref_time: 0x1122_3344_5566_7788,
            });
            let pmsg_out = 0x1140u32;
            assert_eq!(
                perf_get_notification_pmsg(ctx, perf, &[pmsg_out]).unwrap(),
                S_OK
            );
            let pmsg = ctx.mem.read_u32(pmsg_out).unwrap();
            assert_eq!(ctx.mem.read_u32(pmsg).unwrap(), DMUS_NOTIFICATION_PMSG_SIZE);
            assert_eq!(ctx.mem.read_u32(pmsg + 0x08).unwrap(), 0x5566_7788);
            assert_eq!(ctx.mem.read_u32(pmsg + 0x0c).unwrap(), 0x1122_3344);
            assert_eq!(ctx.mem.read_u32(pmsg + 0x10).unwrap(), 3072);
            assert_eq!(
                ctx.mem.read_u32(pmsg + 0x14).unwrap(),
                DMUS_PMSGF_BOTH_TIMES
            );
            assert_eq!(ctx.mem.read_u32(pmsg + 0x24).unwrap(), 0); // pGraph untouched
            assert_eq!(
                ctx.mem.read_u32(pmsg + 0x28).unwrap(),
                DMUS_PMSGT_NOTIFICATION
            );
            assert_eq!(
                ctx.mem.read_u32(pmsg + 0x48).unwrap(),
                DMUS_NOTIFICATION_SEGALMOSTEND
            );
            assert_eq!(ctx.mem.read_u32(pmsg + 0x4c).unwrap(), 3);
            assert_eq!(ctx.mem.read_u32(pmsg + 0x50).unwrap(), 1);
            assert_eq!(perf_free_pmsg(ctx, perf, &[pmsg]).unwrap(), S_OK);
        });
    }

    #[test]
    fn directmusic_sequencer_feeds_synth_deterministically_and_snaps_cleanly() {
        let bank = Bank::parse(&tiny::bytes()).expect("tiny DLS bank");
        let mut mixer = Mixer::default();
        mixer.open_synth(Synth::new(bank));
        let mem = Arena::new(&mut Headless::new(), 1 << 16).expect("arena");

        let mut dm = DirectMusic {
            notify_segment: true,
            notify_measure_beat: true,
            notify_event: 0x100,
            ..DirectMusic::default()
        };

        let part_guid = [9u8; 16];
        let style_guid = [8u8; 16];
        let style = Style {
            guid: style_guid,
            name: "UnitStyle".to_owned(),
            time_sig: TimeSig {
                beats_per_measure: 4,
                beat: 4,
                grids_per_beat: 4,
            },
            millibpm: 120_000,
            bands: Vec::new(),
            parts: vec![dmusic::StylePart {
                guid: part_guid,
                time_sig: TimeSig {
                    beats_per_measure: 4,
                    beat: 4,
                    grids_per_beat: 4,
                },
                measures: 1,
                play_mode: dmusic::DMUS_PLAYMODE_FIXED,
                notes: vec![dmusic::StyleNote {
                    grid_start: 0,
                    variation: 1,
                    duration: 768,
                    time_offset: 0,
                    music_value: 60,
                    velocity: 127,
                    play_mode: dmusic::DMUS_PLAYMODE_FIXED,
                }],
                curves: Vec::new(),
            }],
            patterns: vec![dmusic::Pattern {
                groove_bottom: 1,
                groove_top: 100,
                embellishment: 0,
                measures: 1,
                part_refs: vec![dmusic::PartRef {
                    part_guid,
                    pchannel: 0,
                    subchord_level: 0,
                }],
            }],
        };
        dm.styles.insert(
            1,
            LoadedStyle {
                guid: style_guid,
                name: "UnitStyle".to_owned(),
                filename: "unit.sty".to_owned(),
                source_path: None,
                raw_memory: vec![1, 2, 3, 4],
                parsed: Some(style),
            },
        );
        dm.segments.insert(
            2,
            Segment {
                name: "UnitSeg".to_owned(),
                length: 3072,
                repeats: 0,
                bands: vec![BandEvent {
                    time: 0,
                    band: Band {
                        guid: [0; 16],
                        name: String::new(),
                        instruments: vec![BandInstrument {
                            patch: 1,
                            pchannel: 0,
                            flags: DMUS_IO_INST_PATCH,
                            pan: 64,
                            volume: 127,
                            transpose: 0,
                        }],
                    },
                }],
                styles: vec![StyleRef {
                    time: 0,
                    guid: style_guid,
                    name: "UnitStyle".to_owned(),
                    file: "unit.sty".to_owned(),
                }],
                ..Segment::default()
            },
        );

        let sig = dm.play_segment(2, 0, 0, &mut mixer, &mem);
        assert_eq!(sig, Some(0x100));
        assert!(dm.notifications.iter().any(|n| {
            n.guid_type == GUID_NOTIFICATION_SEGMENT_BYTES && n.option == DMUS_NOTIFICATION_SEGSTART
        }));

        dm.advance(250_000_000, &mut mixer, &mem);
        let blocks = mixer.due(250_000_000, &mem);
        assert!(!blocks.is_empty());
        assert!(
            blocks.iter().flatten().any(|&s| s != 0),
            "DirectMusic playback must render audible PCM via Synth"
        );

        // Snap round-trip preserves memory-backed raw_memory, playback cursor, and notifications.
        let mut w = Writer::with_capacity(1024);
        dm.snap(&mut w);
        let mut restored = DirectMusic::default();
        let mut r = Reader::new(&w.out);
        restored.snap(&mut r);
        assert!(!r.failed());
        assert_eq!(restored.styles[&1].raw_memory, vec![1, 2, 3, 4]);
        assert_eq!(restored.playing, dm.playing);
        assert_eq!(restored.notifications, dm.notifications);
        assert_eq!(restored.midi_queue, dm.midi_queue);
        assert_eq!(restored.sounding, dm.sounding);

        // Stop with a non-matching segment filter leaves playback active.
        dm.stop_playback(Some(999), 300_000_000, &mut mixer);
        assert!(dm.playing.is_some());
        dm.stop_playback(Some(2), 300_000_000, &mut mixer);
        assert!(dm.playing.is_none());
    }

    #[test]
    fn enum_port_caps_global_params_and_dls_collection_round_trip_and_snap() {
        use crate::snap::{Reader, Snap, Visitor, Writer};

        // GUID_PerfMasterVolume = {d2ac28b1-b39b-11d1-8704-00600893b1bd}
        const G_VOL: [u8; 16] = [
            0xb1, 0x28, 0xac, 0xd2, 0x9b, 0xb3, 0xd1, 0x11, 0x87, 0x04, 0x00, 0x60, 0x08, 0x93,
            0xb1, 0xbd,
        ];
        // GUID_PerfAutoDownload = {fb09565b-3631-11d2-bcb8-00a0c922e6eb}
        const G_DL: [u8; 16] = [
            0x5b, 0x56, 0x09, 0xfb, 0x31, 0x36, 0xd2, 0x11, 0xbc, 0xb8, 0x00, 0xa0, 0xc9, 0x22,
            0xe6, 0xeb,
        ];

        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            let dm = crate::com::create(ctx, &super::DIRECT_MUSIC, crate::win32::ComState::None)
                .unwrap();
            let port =
                crate::com::create(ctx, &super::DIRECT_MUSIC_PORT, crate::win32::ComState::None)
                    .unwrap();
            let perf = crate::com::create(
                ctx,
                &super::DIRECT_MUSIC_PERFORMANCE,
                crate::win32::ComState::None,
            )
            .unwrap();

            // GetCaps returns DMUS_PC_OUTPUTCLASS (1) and includes DMUS_PC_SOFTWARESYNTH (0x4).
            let caps = ctx.state.heap.alloc(0x134);
            ctx.mem.write_u32(caps, 0x134).unwrap();
            assert_eq!(super::port_get_caps(ctx, port, &[caps]).unwrap(), S_OK);
            assert_ne!(ctx.mem.read_u32(caps + 4).unwrap() & 0x0000_0004, 0);
            assert_eq!(ctx.mem.read_u32(caps + 24).unwrap(), 1);
            let default_guid = ctx.state.heap.alloc(16);
            assert_eq!(
                super::dm_get_default_port(ctx, dm, &[default_guid]).unwrap(),
                S_OK
            );
            assert_eq!(
                ctx.mem.slice(default_guid, 16).unwrap(),
                &super::CLSID_DIRECT_MUSIC_SYNTH
            );

            // SetGlobalParam + GetGlobalParam round-trip master volume & auto-download.
            let g_vol = ctx.state.heap.alloc(16);
            let g_dl = ctx.state.heap.alloc(16);
            let val = ctx.state.heap.alloc(4);
            ctx.mem.write(g_vol, &G_VOL).unwrap();
            ctx.mem.write(g_dl, &G_DL).unwrap();
            ctx.mem.write_u32(val, (-500i32) as u32).unwrap();
            assert_eq!(
                super::perf_set_global_param(ctx, perf, &[g_vol, val, 4]).unwrap(),
                S_OK
            );
            ctx.mem.write_u32(val, 1).unwrap();
            assert_eq!(
                super::perf_set_global_param(ctx, perf, &[g_dl, val, 4]).unwrap(),
                S_OK
            );

            let out = ctx.state.heap.alloc(4);
            assert_eq!(
                super::perf_get_global_param(ctx, perf, &[g_vol, out, 4]).unwrap(),
                S_OK
            );
            assert_eq!(ctx.mem.read_u32(out).unwrap() as i32, -500);
            assert_eq!(
                super::perf_get_global_param(ctx, perf, &[g_dl, out, 4]).unwrap(),
                S_OK
            );
            assert_eq!(ctx.mem.read_u32(out).unwrap(), 1);

            // DirectMusic::snap preserves master_volume and auto_download.
            let mut w = Writer::new();
            ctx.state.dmusic.snap(&mut w);
            let mut restored = DirectMusic::default();
            let mut r = Reader::new(&w.out);
            restored.snap(&mut r);
            assert!(!r.failed());
            assert_eq!(restored.master_volume, -500);
            assert!(restored.auto_download);
        });
    }

    fn constant_dls_bank(sample: i16) -> Vec<u8> {
        let mut pcm = Vec::with_capacity(128);
        for _ in 0..64 {
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        let wave = tiny::wave(22_050, 16, &pcm, &[tiny::wsmp(60, 0, 0, Some((0, 64)))]);
        let rgn = tiny::region((0, 127), 0, 0, 0, &[]);
        let inst = tiny::instrument(0, 0, &[rgn], &[]);
        tiny::bank(&[inst], &[wave], &[0])
    }

    fn load_memory_collection(ctx: &mut Ctx<'_>, loader: u32, dls_bytes: &[u8]) -> u32 {
        const CLSID_COLL_BYTES: [u8; 16] = [
            0xb0, 0xf4, 0x0f, 0x48, 0xb2, 0x28, 0xd1, 0x11, 0xbe, 0xf7, 0x00, 0xc0, 0x4f, 0xbf,
            0x8f, 0xef,
        ];
        const IID_COLL_BYTES: [u8; 16] = [
            0x7c, 0x28, 0xac, 0xd2, 0x9b, 0xb3, 0xd1, 0x11, 0x87, 0x04, 0x00, 0x60, 0x08, 0x93,
            0xb1, 0xbd,
        ];

        let dls_ptr = ctx.state.heap.alloc(dls_bytes.len() as u32);
        ctx.mem.write(dls_ptr, dls_bytes).unwrap();
        let desc = ctx.state.heap.alloc(0x350);
        ctx.mem.slice_mut(desc, 0x350).unwrap().fill(0);
        ctx.mem.write_u32(desc, 0x350).unwrap();
        ctx.mem
            .write_u32(desc + 0x04, DMUS_OBJ_CLASS | DMUS_OBJ_MEMORY)
            .unwrap();
        ctx.mem.write(desc + 0x18, &CLSID_COLL_BYTES).unwrap();
        ctx.mem
            .write_u32(desc + 0x340, dls_bytes.len() as u32)
            .unwrap();
        ctx.mem.write_u32(desc + 0x348, dls_ptr).unwrap();
        let riid = ctx.state.heap.alloc(16);
        ctx.mem.write(riid, &IID_COLL_BYTES).unwrap();
        let out_coll = ctx.state.heap.alloc(4);
        assert_eq!(
            super::loader_get_object(ctx, loader, &[desc, riid, out_coll]).unwrap(),
            S_OK
        );
        let coll = ctx.mem.read_u32(out_coll).unwrap();
        assert_ne!(coll, 0);
        coll
    }

    #[test]
    fn custom_dls_collection_connects_plays_audible_pcm_and_rehydrates_bit_exact() {
        use crate::snap::{Reader, Snap, Visitor, Writer};

        const G_CONNECT_DLS: [u8; 16] = [
            0x6b, 0xae, 0xb1, 0x1d, 0x2e, 0xe9, 0xd1, 0x11, 0xa8, 0xc5, 0x00, 0xc0, 0x4f, 0xa3,
            0x72, 0x6e,
        ];

        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            // Start unbanked (`mixer.midi_out() == false`), matching custom-DLS titles.
            assert!(!ctx.state.mixer.midi_out());

            let loader =
                crate::com::create(ctx, &super::DIRECT_MUSIC_LOADER, ComState::None).unwrap();
            let perf =
                crate::com::create(ctx, &super::DIRECT_MUSIC_PERFORMANCE, ComState::None).unwrap();

            let coll = load_memory_collection(ctx, loader, &tiny::bytes());

            // Create a sequence-track segment and bind the custom DLS collection to it.
            let seg =
                crate::com::create(ctx, &super::DIRECT_MUSIC_SEGMENT, ComState::None).unwrap();
            ctx.state.dmusic.segments.insert(
                seg,
                Segment {
                    name: "CustomDlsSeg".to_owned(),
                    length: 3072,
                    seq_items: vec![dmusic::SeqItem {
                        time: 0,
                        duration: 1536,
                        pchannel: 0,
                        status: 0x90,
                        byte1: 60,
                        byte2: 120,
                    }],
                    ..Segment::default()
                },
            );

            let g_conn = ctx.state.heap.alloc(16);
            ctx.mem.write(g_conn, &G_CONNECT_DLS).unwrap();
            assert_eq!(
                super::seg_set_param(ctx, seg, &[g_conn, 0xffff_ffff, 0, 0, coll]).unwrap(),
                S_OK
            );
            assert_eq!(
                super::perf_play_segment(ctx, perf, &[seg, 0x400, 0, 0, 0]).unwrap(),
                S_OK
            );
            assert!(
                ctx.state.mixer.midi_out(),
                "PlaySegment opens Synth on the connected custom DLS bank"
            );

            // Advance 100 ms into the sounding note so voices are live in Synth.
            ctx.state
                .dmusic
                .advance(100_000_000, &mut ctx.state.mixer, &*ctx.mem);
            let prefix = ctx.state.mixer.due(100_000_000, &*ctx.mem);
            assert!(
                prefix.iter().flatten().any(|&s| s != 0),
                "custom DLS bank must render audible PCM"
            );

            // Snapshot mid-note and cold-restore onto a fresh unbanked Mixer + DirectMusic.
            let mut w = Writer::new();
            ctx.state.mixer.snap(&mut w);
            ctx.state.dmusic.snap(&mut w);

            let mut cold_mixer = Mixer::default();
            let mut cold_dm = DirectMusic::default();
            let mut r = Reader::new(&w.out);
            cold_mixer.snap(&mut r);
            cold_dm.snap(&mut r);
            assert!(!r.failed());
            assert!(cold_mixer.synth_awaiting_bank());
            cold_dm
                .rehydrate_assets(|_| None, &mut cold_mixer)
                .expect("rehydrate custom DLS bank from raw_memory");
            assert!(!cold_mixer.synth_awaiting_bank());

            // Both live and cold-restored render bit-exact tail PCM across the next 200 ms.
            ctx.state
                .dmusic
                .advance(300_000_000, &mut ctx.state.mixer, &*ctx.mem);
            cold_dm.advance(300_000_000, &mut cold_mixer, &*ctx.mem);
            let tail_live = ctx.state.mixer.due(300_000_000, &*ctx.mem);
            let tail_cold = cold_mixer.due(300_000_000, &*ctx.mem);
            assert!(!tail_live.is_empty());
            assert_eq!(tail_live, tail_cold);

            // Restoring a snapshot with a synth and NO active custom collection onto an
            // unbanked mixer must fail and clear the awaiting placeholder (ADR-0008).
            let mut orphan_mixer = Mixer::default();
            let mut orphan_dm = DirectMusic::default();
            let mut r2 = Reader::new(&w.out);
            orphan_mixer.snap(&mut r2);
            orphan_dm.snap(&mut r2);
            orphan_dm.active_collection = None;
            assert_eq!(
                orphan_dm.rehydrate_assets(|_| None, &mut orphan_mixer),
                Err("mixer synth missing bank")
            );
            assert!(!orphan_mixer.midi_out());
        });
    }

    #[test]
    fn switching_between_two_custom_dls_banks_preserves_boundaries_and_snaps_bit_exact() {
        use crate::snap::{Reader, Snap, Visitor, Writer};

        const G_CONNECT_DLS: [u8; 16] = [
            0x6b, 0xae, 0xb1, 0x1d, 0x2e, 0xe9, 0xd1, 0x11, 0xa8, 0xc5, 0x00, 0xc0, 0x4f, 0xa3,
            0x72, 0x6e,
        ];
        const G_DOWNLOAD: [u8; 16] = [
            0xa7, 0x28, 0xac, 0xd2, 0x9b, 0xb3, 0xd1, 0x11, 0x87, 0x04, 0x00, 0x60, 0x08, 0x93,
            0xb1, 0xbd,
        ];

        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            let loader =
                crate::com::create(ctx, &super::DIRECT_MUSIC_LOADER, ComState::None).unwrap();
            let perf =
                crate::com::create(ctx, &super::DIRECT_MUSIC_PERFORMANCE, ComState::None).unwrap();

            // Bank A emits positive PCM; Bank B emits negative PCM.
            let coll_a = load_memory_collection(ctx, loader, &constant_dls_bank(16_000));
            let coll_b = load_memory_collection(ctx, loader, &constant_dls_bank(-16_000));

            let seg_a =
                crate::com::create(ctx, &super::DIRECT_MUSIC_SEGMENT, ComState::None).unwrap();
            let seg_b =
                crate::com::create(ctx, &super::DIRECT_MUSIC_SEGMENT, ComState::None).unwrap();
            let make_seg = |name: &str| Segment {
                name: name.to_owned(),
                length: 3072, // 1 measure at 120 BPM = 2.0 s
                repeats: u32::MAX,
                seq_items: vec![dmusic::SeqItem {
                    time: 0,
                    duration: 2800,
                    pchannel: 0,
                    status: 0x90,
                    byte1: 60,
                    byte2: 127,
                }],
                ..Segment::default()
            };
            ctx.state.dmusic.segments.insert(seg_a, make_seg("SegA"));
            ctx.state.dmusic.segments.insert(seg_b, make_seg("SegB"));

            let g_conn = ctx.state.heap.alloc(16);
            ctx.mem.write(g_conn, &G_CONNECT_DLS).unwrap();
            let g_dl = ctx.state.heap.alloc(16);
            ctx.mem.write(g_dl, &G_DOWNLOAD).unwrap();
            assert_eq!(
                super::seg_set_param(ctx, seg_a, &[g_conn, 0xffff_ffff, 0, 0, coll_a]).unwrap(),
                S_OK
            );
            assert_eq!(
                super::seg_set_param(ctx, seg_b, &[g_conn, 0xffff_ffff, 0, 0, coll_b]).unwrap(),
                S_OK
            );

            // 1. Start Segment A on Bank A (t = 0).
            assert_eq!(
                super::perf_play_segment(ctx, perf, &[seg_a, 0, 0, 0, 0]).unwrap(),
                S_OK
            );
            assert_eq!(ctx.state.dmusic.active_collection, Some(coll_a));

            // 2. GUID_DOWNLOAD and DMUS_SEGF_SECONDARY for Segment B while A plays
            //    must NOT clobber Bank A's active synth.
            assert_eq!(
                super::seg_set_param(ctx, seg_b, &[g_dl, 0xffff_ffff, 0, 0, perf]).unwrap(),
                S_OK
            );
            assert_eq!(ctx.state.dmusic.active_collection, Some(coll_a));
            assert_eq!(
                super::perf_play_segment(ctx, perf, &[seg_b, DMUS_SEGF_SECONDARY, 0, 0, 0])
                    .unwrap(),
                S_OK
            );
            assert_eq!(ctx.state.dmusic.active_collection, Some(coll_a));

            // 3. Queue Segment B measure-aligned (`DMUS_SEGF_MEASURE`) at t = 500 ms.
            //    Bank A stays active until the 2.0 s measure boundary, then switches cleanly
            //    to Bank B after draining & catching up pre-boundary Bank A audio.
            ctx.state
                .dmusic
                .advance(500_000_000, &mut ctx.state.mixer, &*ctx.mem);
            let before_switch = ctx.state.mixer.due(500_000_000, &*ctx.mem);
            assert!(
                before_switch.iter().flatten().any(|&s| s > 0)
                    && before_switch.iter().flatten().all(|&s| s >= 0),
                "pre-boundary audio must come strictly from Bank A"
            );

            ctx.state.dmusic.play_segment(
                seg_b,
                DMUS_SEGF_MEASURE,
                500_000_000,
                &mut ctx.state.mixer,
                &*ctx.mem,
            );
            assert_eq!(ctx.state.dmusic.active_collection, Some(coll_a));

            // Advance past the 2.0 s measure boundary in one step (to 2.5 s):
            // pre-boundary blocks must carry Bank A (+), post-boundary blocks Bank B (-).
            ctx.state
                .dmusic
                .advance(2_500_000_000, &mut ctx.state.mixer, &*ctx.mem);
            assert_eq!(ctx.state.dmusic.active_collection, Some(coll_b));
            let across = ctx.state.mixer.due(2_500_000_000, &*ctx.mem);
            assert!(
                across.first().unwrap().iter().any(|&s| s > 0),
                "outgoing measure before 2.0 s boundary must still render Bank A"
            );
            assert!(
                across.last().unwrap().iter().any(|&s| s < 0),
                "incoming measure after 2.0 s boundary must render Bank B"
            );

            // 4. Cold snapshot mid-Bank-B reproduces tail PCM bit-exact.
            let mut w = Writer::new();
            ctx.state.mixer.snap(&mut w);
            ctx.state.dmusic.snap(&mut w);

            let mut cold_mixer = Mixer::default();
            let mut cold_dm = DirectMusic::default();
            let mut r = Reader::new(&w.out);
            cold_mixer.snap(&mut r);
            cold_dm.snap(&mut r);
            assert!(!r.failed());
            cold_dm
                .rehydrate_assets(|_| None, &mut cold_mixer)
                .expect("rehydrate Bank B");
            assert_eq!(cold_dm.active_collection, Some(coll_b));

            ctx.state
                .dmusic
                .advance(2_800_000_000, &mut ctx.state.mixer, &*ctx.mem);
            cold_dm.advance(2_800_000_000, &mut cold_mixer, &*ctx.mem);
            let live_tail = ctx.state.mixer.due(2_800_000_000, &*ctx.mem);
            let cold_tail = cold_mixer.due(2_800_000_000, &*ctx.mem);
            assert!(!live_tail.is_empty());
            assert_eq!(live_tail, cold_tail);
            assert!(live_tail.iter().flatten().any(|&s| s < 0));

            // 5. Immediate switch back to Segment A swaps immediately to Bank A.
            ctx.state
                .dmusic
                .play_segment(seg_a, 0, 2_800_000_000, &mut ctx.state.mixer, &*ctx.mem);
            assert_eq!(ctx.state.dmusic.active_collection, Some(coll_a));
            ctx.state
                .dmusic
                .advance(3_000_000_000, &mut ctx.state.mixer, &*ctx.mem);
            let back_to_a = ctx.state.mixer.due(3_000_000_000, &*ctx.mem);
            assert!(back_to_a.last().unwrap().iter().any(|&s| s > 0));
        });
    }

    #[test]
    fn loop_points_disable_tempo_segment_state_time_tempo_pmsg_and_stop_match_dx7() {
        const G_TEMPO_PARAM: [u8; 16] = [
            0xa5, 0x28, 0xac, 0xd2, 0x9b, 0xb3, 0xd1, 0x11, 0x87, 0x04, 0x00, 0x60, 0x08, 0x93,
            0xb1, 0xbd,
        ];
        const G_DISABLE_TEMPO: [u8; 16] = [
            0x7d, 0x70, 0xfc, 0x45, 0xb4, 0x1d, 0xd2, 0x11, 0xbc, 0xac, 0x00, 0xa0, 0xc9, 0x22,
            0xe6, 0xeb,
        ];

        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            let perf =
                crate::com::create(ctx, &super::DIRECT_MUSIC_PERFORMANCE, ComState::None).unwrap();
            let seg =
                crate::com::create(ctx, &super::DIRECT_MUSIC_SEGMENT, ComState::None).unwrap();
            ctx.state.dmusic.segments.insert(
                seg,
                Segment {
                    name: "TempoTest".to_owned(),
                    length: 6144,
                    repeats: u32::MAX,
                    ..Segment::default()
                },
            );

            // SetLoopPoints / GetLoopPoints round-trip.
            let loop_start_out = ctx.state.heap.alloc(4);
            let loop_end_out = ctx.state.heap.alloc(4);
            assert_eq!(seg_set_loop_points(ctx, seg, &[768, 3072]).unwrap(), S_OK);
            assert_eq!(
                seg_get_loop_points(ctx, seg, &[loop_start_out, loop_end_out]).unwrap(),
                S_OK
            );
            assert_eq!(ctx.mem.read_u32(loop_start_out).unwrap(), 768);
            assert_eq!(ctx.mem.read_u32(loop_end_out).unwrap(), 3072);

            // GUID_DisableTempo is accepted by IDirectMusicSegment::SetParam.
            let g_disable = ctx.state.heap.alloc(16);
            ctx.mem.write(g_disable, &G_DISABLE_TEMPO).unwrap();
            assert_eq!(
                seg_set_param(ctx, seg, &[g_disable, 0xffff_ffff, 0, 0, 0]).unwrap(),
                S_OK
            );

            // PlaySegment writes ppSegmentState; GetSeek and GetTime advance with declared clock.
            let state_out = ctx.state.heap.alloc(4);
            assert_eq!(
                perf_play_segment(ctx, perf, &[seg, 0, 0, 0, state_out]).unwrap(),
                S_OK
            );
            let seg_state = ctx.mem.read_u32(state_out).unwrap();
            assert_eq!(
                ctx.state.com.interface_of(seg_state),
                Some("IDirectMusicSegmentState")
            );

            let rt_out = ctx.state.heap.alloc(8);
            let mt_out = ctx.state.heap.alloc(4);
            let seek_out = ctx.state.heap.alloc(4);
            assert_eq!(perf_get_time(ctx, perf, &[rt_out, mt_out]).unwrap(), S_OK);
            assert_eq!(ctx.mem.read_u32(mt_out).unwrap(), 0);
            assert_eq!(
                seg_state_get_seek(ctx, seg_state, &[seek_out]).unwrap(),
                S_OK
            );
            assert_eq!(ctx.mem.read_u32(seek_out).unwrap(), 0);

            // At 120 BPM (768 ticks/beat, 2 beats/sec = 1536 ticks/sec), 500 ms -> 768 ticks.
            ctx.clock_millis = 500;
            assert_eq!(perf_get_time(ctx, perf, &[rt_out, mt_out]).unwrap(), S_OK);
            let rt_bytes = ctx.mem.slice(rt_out, 8).unwrap();
            let rt_val = u64::from_le_bytes(rt_bytes.try_into().unwrap());
            assert_eq!(rt_val, 5_000_000);
            assert_eq!(ctx.mem.read_u32(mt_out).unwrap(), 768);
            assert_eq!(
                seg_state_get_seek(ctx, seg_state, &[seek_out]).unwrap(),
                S_OK
            );
            assert_eq!(ctx.mem.read_u32(seek_out).unwrap(), 768);

            // AllocPMsg + SendPMsg(DMUS_PMSGT_TEMPO) at pack(8) +0x28/+0x38 re-anchors
            // anchor_tick / anchor_nanos before updating tempo, and GetParam(GUID_TempoParam)
            // reports the updated tempo.
            let pmsg_out = ctx.state.heap.alloc(4);
            assert_eq!(perf_alloc_pmsg(ctx, perf, &[0x40, pmsg_out]).unwrap(), S_OK);
            let pmsg = ctx.mem.read_u32(pmsg_out).unwrap();
            assert_eq!(ctx.mem.read_u32(pmsg).unwrap(), 0x40);
            ctx.mem.write_u32(pmsg + 0x28, 4).unwrap(); // DMUS_PMSGT_TEMPO
            ctx.mem.write(pmsg + 0x38, &240.0f64.to_le_bytes()).unwrap();
            assert_eq!(perf_send_pmsg(ctx, perf, &[pmsg]).unwrap(), S_OK);

            let playing = ctx.state.dmusic.playing.as_ref().expect("still playing");
            assert_eq!(playing.anchor_tick, 768);
            assert_eq!(playing.anchor_nanos, 500_000_000);
            assert_eq!(playing.millibpm, 240_000);

            // Advance another 250 ms at 240 BPM (3072 ticks/sec -> +768 ticks = 1536).
            ctx.clock_millis = 750;
            assert_eq!(
                seg_state_get_seek(ctx, seg_state, &[seek_out]).unwrap(),
                S_OK
            );
            assert_eq!(ctx.mem.read_u32(seek_out).unwrap(), 1536);

            let g_tempo = ctx.state.heap.alloc(16);
            ctx.mem.write(g_tempo, &G_TEMPO_PARAM).unwrap();
            let next_out = ctx.state.heap.alloc(4);
            let param_out = ctx.state.heap.alloc(16);
            assert_eq!(
                perf_get_param(
                    ctx,
                    perf,
                    &[g_tempo, 0xffff_ffff, 0, 0, next_out, param_out]
                )
                .unwrap(),
                S_OK
            );
            let tempo_bytes = ctx.mem.slice(param_out + 8, 8).unwrap();
            let got_tempo = f64::from_le_bytes(tempo_bytes.try_into().unwrap());
            assert_eq!(got_tempo, 240.0);

            // Unknown dwType in SendPMsg hits a clean NotWritten wall.
            assert_eq!(perf_alloc_pmsg(ctx, perf, &[0x40, pmsg_out]).unwrap(), S_OK);
            let bad_pmsg = ctx.mem.read_u32(pmsg_out).unwrap();
            ctx.mem.write_u32(bad_pmsg + 0x28, 99).unwrap();
            let err = perf_send_pmsg(ctx, perf, &[bad_pmsg]).unwrap_err();
            assert!(matches!(
                err,
                Stop::NotWritten { ref what, .. }
                    if what.contains("IDirectMusicPerformance::SendPMsg: dwType 99")
            ));

            // Stop with an unknown/stale pSegmentState does NOT stop active playback.
            let stale_state =
                crate::com::create(ctx, &super::DIRECT_MUSIC_SEGMENT_STATE, ComState::None)
                    .unwrap();
            assert_eq!(perf_stop(ctx, perf, &[0, stale_state, 0, 0]).unwrap(), S_OK);
            assert!(ctx.state.dmusic.playing.is_some());

            // Stop with the live pSegmentState stops the matching segment.
            assert_eq!(perf_stop(ctx, perf, &[0, seg_state, 0, 0]).unwrap(), S_OK);
            assert!(ctx.state.dmusic.playing.is_none());
        });
    }

    #[test]
    fn disable_tempo_keeps_send_pmsg_tempo_across_measures_and_loops_and_snaps() {
        use crate::dmusic::TempoEvent;
        use crate::snap::{Reader, Snap, Visitor, Writer};

        const G_DISABLE_TEMPO: [u8; 16] = [
            0x7d, 0x70, 0xfc, 0x45, 0xb4, 0x1d, 0xd2, 0x11, 0xbc, 0xac, 0x00, 0xa0, 0xc9, 0x22,
            0xe6, 0xeb,
        ];

        with_test_ctx(crate::guest::heap::HEAP_BASE as usize + 0x10_0000, |ctx| {
            let perf =
                crate::com::create(ctx, &super::DIRECT_MUSIC_PERFORMANCE, ComState::None).unwrap();
            let seg =
                crate::com::create(ctx, &super::DIRECT_MUSIC_SEGMENT, ComState::None).unwrap();
            ctx.state.dmusic.segments.insert(
                seg,
                Segment {
                    name: "SpeedScaled".to_owned(),
                    length: 3072, // 1 measure
                    repeats: u32::MAX,
                    tempos: vec![TempoEvent {
                        time: 0,
                        millibpm: 160_000,
                    }],
                    ..Segment::default()
                },
            );

            assert_eq!(
                perf_play_segment(ctx, perf, &[seg, 0, 0, 0, 0]).unwrap(),
                S_OK
            );
            assert_eq!(ctx.state.dmusic.playing.as_ref().unwrap().millibpm, 160_000);

            // Disable the segment's tempo track, then modulate tempo to 210 BPM via SendPMsg.
            let g_disable = ctx.state.heap.alloc(16);
            ctx.mem.write(g_disable, &G_DISABLE_TEMPO).unwrap();
            assert_eq!(
                seg_set_param(ctx, seg, &[g_disable, 0xffff, 0, 0, 0]).unwrap(),
                S_OK
            );
            let pmsg_out = ctx.state.heap.alloc(4);
            assert_eq!(perf_alloc_pmsg(ctx, perf, &[0x40, pmsg_out]).unwrap(), S_OK);
            let pmsg = ctx.mem.read_u32(pmsg_out).unwrap();
            ctx.mem.write_u32(pmsg + 0x28, 4).unwrap(); // DMUS_PMSGT_TEMPO
            ctx.mem.write(pmsg + 0x38, &210.0f64.to_le_bytes()).unwrap();
            assert_eq!(perf_send_pmsg(ctx, perf, &[pmsg]).unwrap(), S_OK);
            assert_eq!(ctx.state.dmusic.playing.as_ref().unwrap().millibpm, 210_000);

            // Advance 2.0 s (past the 1-measure loop boundary at 210 BPM = 1.14 s):
            // tempo must stay at 210_000 millibpm rather than snapping back to 160_000.
            ctx.state
                .dmusic
                .advance(2_000_000_000, &mut ctx.state.mixer, &*ctx.mem);
            assert_eq!(
                ctx.state.dmusic.playing.as_ref().unwrap().millibpm,
                210_000,
                "GUID_DisableTempo must prevent tempo track from overwriting SendPMsg tempo"
            );

            // LLSNAP v2 round-trip preserves disabled tempo state across subsequent loops.
            let mut w = Writer::new();
            ctx.state.dmusic.snap(&mut w);
            let mut restored = DirectMusic::default();
            let mut r = Reader::new(&w.out);
            restored.snap(&mut r);
            assert!(!r.failed());
            restored.advance(4_000_000_000, &mut ctx.state.mixer, &*ctx.mem);
            assert_eq!(restored.playing.as_ref().unwrap().millibpm, 210_000);
        });
    }
}
