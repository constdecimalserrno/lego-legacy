//! DirectSound.
//!
//! Mixing is real and runs whether or not a device is listening, because a
//! test reads what was mixed rather than what was heard. What reaches a
//! host device is `--audio`'s business and the host's.
//!
//! A buffer the title plays becomes a voice in the machine's mixer at the
//! declared time it was played: its samples read from the buffer's own bytes
//! as the mix reaches them, taken to the mix's rate, and weighed by its volume,
//! its pan, and where it is from the listener. Where it has got to, and whether
//! it is still playing, follow from the declared clock (ADR-0003).

use super::{stdcall, ComState, Ctx, Shim};
use crate::com::{self, method, ok, wall, Interface, ADD_REF, QUERY_INTERFACE, RELEASE, S_OK};
use crate::cpu::x87::maths;
use crate::cpu::Stop;
use crate::guest::GuestMem;
use crate::sound::{frame_at, Format, Pcm};
use std::collections::BTreeMap;

pub const SHIMS: &[Shim] = &[
    // DirectSound exports its creator by ordinal as well as by name, and Rock
    // Raiders imports the ordinal.
    stdcall("DSOUND", "#1", 3, create),
    stdcall("DSOUND", "#2", 2, enumerate_a),
    stdcall("DSOUND", "DirectSoundCreate", 3, create),
    stdcall("DSOUND", "DirectSoundEnumerateA", 2, enumerate_a),
];

/// Every buffer, by the object the guest holds, and the listener.
#[derive(Default)]
pub struct Sounds {
    buffers: BTreeMap<u32, Buffer>,
    listener: Listener,
    primary_format: Option<Format>,
}

/// Read-only summary of one DirectSound buffer (#309).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferSummary {
    pub addr: u32,
    pub bytes: u32,
    pub volume: i32,
    pub pan: i32,
    pub frequency: Option<u32>,
    pub looping: bool,
    pub playing: bool,
}

impl Sounds {
    #[must_use]
    pub fn buffer_count(&self) -> usize {
        self.buffers.len()
    }

    /// Read-only summary of currently playing DirectSound buffers at `declared_ms` (#309).
    #[must_use]
    pub fn active_buffers(&self, declared_ms: u64) -> Vec<BufferSummary> {
        self.buffers
            .iter()
            .filter_map(|(&addr, buf)| {
                let playing = buf.started.is_some_and(|started| {
                    if buf.looping || buf.bytes == 0 {
                        return true;
                    }
                    let Some(fmt) = &buf.format else {
                        return true;
                    };
                    let rate = u64::from(buf.frequency.unwrap_or(fmt.rate)).max(1);
                    let align = u64::from(fmt.block_align).max(1);
                    let total_frames = u64::from(buf.bytes) / align;
                    let start_frames = u64::from(buf.offset) / align;
                    let elapsed_ms = declared_ms.saturating_sub(started);
                    let played_frames = elapsed_ms.saturating_mul(rate) / 1000;
                    start_frames.saturating_add(played_frames) < total_frames
                });
                if !playing {
                    return None;
                }
                Some(BufferSummary {
                    addr,
                    bytes: buf.bytes,
                    volume: buf.volume,
                    pan: buf.pan,
                    frequency: buf
                        .frequency
                        .or_else(|| buf.format.as_ref().map(|f| f.rate)),
                    looping: buf.looping,
                    playing: true,
                })
            })
            .collect()
    }
}

/// A buffer: its bytes, and what it plays and how.
#[derive(Clone, Debug)]
struct Buffer {
    /// Where its bytes are in guest memory, and how many there are. The
    /// primary buffer has none of its own.
    store: u32,
    bytes: u32,
    /// `DSBCAPS_*` flags the buffer was created with.
    flags: u32,
    /// The format its bytes are in; `None` for the primary buffer, which
    /// plays the mix.
    format: Option<Format>,
    /// Hundredths of a decibel below full, from 0 to -10000.
    volume: i32,
    /// Hundredths of a decibel taken off one side: negative is the right.
    pan: i32,
    /// The rate it plays at, or `None` for its format's own.
    frequency: Option<u32>,
    looping: bool,
    /// The declared millisecond it started playing at, while it plays.
    started: Option<u64>,
    /// Where in its bytes it starts, or stopped.
    offset: u32,
    /// The thousandths of a frame it had played past `offset` when a change
    /// while it plays brought it up to date, which it goes on from rather
    /// than rounds away (#99).
    part: u64,
    /// Where it is, when the title made it with 3D.
    place: Option<Place>,
    /// Cached `(millis, at, playing)` result of `progress(millis)` to skip
    /// repeated 64-bit divisions within the same declared millisecond.
    /// `u64::MAX` marks the cache invalid.
    cached_millis: u64,
    cached_at: u32,
    cached_playing: bool,
}

/// `DS3DMODE_*`: how a 3D buffer's position is taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// In the world, and heard from where the listener is.
    Normal,
    /// Relative to the listener, wherever the listener is.
    HeadRelative,
    /// Not in 3D at all.
    Disabled,
}

impl Mode {
    fn from_ds(value: u32) -> Option<Self> {
        Some(match value {
            0 => Self::Normal,
            1 => Self::HeadRelative,
            2 => Self::Disabled,
            _ => return None,
        })
    }

    fn to_ds(self) -> u32 {
        match self {
            Self::Normal => 0,
            Self::HeadRelative => 1,
            Self::Disabled => 2,
        }
    }
}

/// A 3D buffer's position, and how its loudness falls off.
#[derive(Clone, Copy, Debug)]
struct Place {
    position: [f32; 3],
    min_distance: f32,
    max_distance: f32,
    mode: Mode,
}

impl Default for Place {
    /// `DS3D_DEFAULTMINDISTANCE` and `_MAXDISTANCE`, in normal mode, at the
    /// origin.
    fn default() -> Self {
        Self {
            position: [0.0; 3],
            min_distance: 1.0,
            max_distance: 1_000_000_000.0,
            mode: Mode::Normal,
        }
    }
}

/// Where the one who hears is, and which way they face.
#[derive(Clone, Copy, Debug)]
struct Listener {
    position: [f32; 3],
    front: [f32; 3],
    top: [f32; 3],
    /// Metres to a unit, which only a Doppler shift would use.
    distance_factor: f32,
    rolloff_factor: f32,
    doppler_factor: f32,
}

impl Default for Listener {
    /// DirectSound's own: at the origin, looking down z with y up, and every
    /// factor one.
    fn default() -> Self {
        Self {
            position: [0.0; 3],
            front: [0.0, 0.0, 1.0],
            top: [0.0, 1.0, 0.0],
            distance_factor: 1.0,
            rolloff_factor: 1.0,
            doppler_factor: 1.0,
        }
    }
}

impl crate::snap::Snap for Mode {
    fn snap(&mut self, v: &mut dyn crate::snap::Visitor) {
        let mut tag = self.to_ds() as u8;
        v.u8(&mut tag);
        if v.is_reading() {
            match Self::from_ds(u32::from(tag)) {
                Some(m) => *self = m,
                None => v.mark_corrupt("dsound::Mode tag"),
            }
        }
    }
}

impl crate::snap::Snap for Place {
    fn snap(&mut self, v: &mut dyn crate::snap::Visitor) {
        let Self {
            position,
            min_distance,
            max_distance,
            mode,
        } = self;
        for p in position {
            v.f32(p);
        }
        v.f32(min_distance);
        v.f32(max_distance);
        mode.snap(v);
    }
}

impl crate::snap::Snap for Listener {
    fn snap(&mut self, v: &mut dyn crate::snap::Visitor) {
        let Self {
            position,
            front,
            top,
            distance_factor,
            rolloff_factor,
            doppler_factor,
        } = self;
        for p in position {
            v.f32(p);
        }
        for f in front {
            v.f32(f);
        }
        for t in top {
            v.f32(t);
        }
        v.f32(distance_factor);
        v.f32(rolloff_factor);
        v.f32(doppler_factor);
    }
}

impl crate::snap::Snap for Buffer {
    fn snap(&mut self, v: &mut dyn crate::snap::Visitor) {
        let Self {
            store,
            bytes,
            flags,
            format,
            volume,
            pan,
            frequency,
            looping,
            started,
            offset,
            part,
            place,
            cached_millis,
            cached_at,
            cached_playing,
        } = self;
        v.u32(store);
        v.u32(bytes);
        v.u32(flags);
        crate::snap::snap_option_with(
            v,
            format,
            || Format {
                tag: 0,
                channels: 0,
                rate: 0,
                block_align: 0,
                bits: 0,
                coefficients: Vec::new(),
            },
            |f, v| f.snap(v),
        );
        v.i32(volume);
        v.i32(pan);
        crate::snap::snap_option(v, frequency, |f, v| v.u32(f));
        v.bool(looping);
        crate::snap::snap_option(v, started, |s, v| v.u64(s));
        v.u32(offset);
        v.u64(part);
        crate::snap::snap_option(v, place, |p, v| p.snap(v));
        v.u64(cached_millis);
        v.u32(cached_at);
        v.bool(cached_playing);
    }
}

impl crate::snap::Snap for Sounds {
    fn snap(&mut self, v: &mut dyn crate::snap::Visitor) {
        let Self {
            buffers,
            listener,
            primary_format,
        } = self;
        crate::snap::snap_btree_map_with(
            v,
            buffers,
            u32::default,
            || Buffer {
                store: 0,
                bytes: 0,
                flags: 0,
                format: None,
                volume: 0,
                pan: 0,
                frequency: None,
                looping: false,
                started: None,
                offset: 0,
                part: 0,
                place: None,
                cached_millis: u64::MAX,
                cached_at: 0,
                cached_playing: false,
            },
            |k, v| v.u32(k),
            |b, v| b.snap(v),
        );
        listener.snap(v);
        crate::snap::snap_option_with(
            v,
            primary_format,
            || Format {
                tag: 0,
                channels: 0,
                rate: 0,
                block_align: 0,
                bits: 0,
                coefficients: Vec::new(),
            },
            |f, v| f.snap(v),
        );
    }
}

/// `DSBSTATUS_PLAYING` and `DSBSTATUS_LOOPING`.
const DSBSTATUS_PLAYING: u32 = 0x1;
const DSBSTATUS_LOOPING: u32 = 0x4;

/// `DSERR_OUTOFMEMORY`, `DSERR_INVALIDPARAM`, and `DSERR_INVALIDCALL`.
const DSERR_OUTOFMEMORY: u32 = 0x8007_000e;
const DSERR_INVALIDPARAM: u32 = 0x8007_0057;
const DSERR_INVALIDCALL: u32 = 0x8878_0032;

fn create(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // DirectSoundCreate(guid, out, outer).
    let object = make(ctx)?;
    ctx.mem.write_u32(args[1], object).map_err(Stop::Fault)?;
    Ok(S_OK)
}

fn enumerate_a(ctx: &mut Ctx<'_>, args: &[u32]) -> Result<u32, Stop> {
    // DirectSoundEnumerateA(lpDSEnumCallback, lpContext): one primary sound
    // driver identified by NULL GUID, matching Windows' default device.
    let (callback, context) = (args[0], args[1]);
    let description = ctx.intern("Primary Sound Driver").map_err(Stop::Fault)?;
    let module = ctx.intern("").map_err(Stop::Fault)?;
    ctx.log
        .line("dsound enumerate: one driver, and it is the primary");
    if callback != 0 {
        ctx.call_guest = Some((callback, vec![0, description, module, context]));
    }
    Ok(S_OK)
}

/// `IClassFactory` over DirectSound, which is how a title that goes through
/// COM rather than through `DirectSoundCreate` asks for one (#60).
///
/// Alpha Team's sound server does exactly that: it makes DirectSound by class
/// and then asks the factory for the object.
pub static CLASS_FACTORY: Interface = Interface {
    name: "IClassFactory(DirectSound)",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        method("CreateInstance", 3, factory_create),
        method("LockServer", 1, lock_server),
    ],
};

/// Make the class factory itself, which `CoCreateInstance` hands back.
///
/// # Errors
/// When the object will not fit in guest memory.
pub fn make_factory(ctx: &mut Ctx<'_>) -> Result<u32, Stop> {
    com::create(ctx, &CLASS_FACTORY, ComState::None).map_err(Stop::Fault)
}

/// Make a DirectSound object, however it was asked for.
///
/// # Errors
/// When the object will not fit in guest memory.
pub fn make(ctx: &mut Ctx<'_>) -> Result<u32, Stop> {
    let object = com::create(ctx, &DIRECT_SOUND, ComState::None).map_err(Stop::Fault)?;
    ctx.log.line(&format!("dsound created at {object:#010x}"));
    Ok(object)
}

fn factory_create(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    // CreateInstance(outer, interface, out). The object is the same one
    // `DirectSoundCreate` makes; what the caller asked for it as is checked
    // the way every other face is.
    let interface = crate::com::iid_text(&crate::com::read_iid(ctx, args[1])?);
    // IID_IDirectSound, and IUnknown, which everything answers to.
    if interface != "279afa83-4981-11ce-a521-0020af0be560"
        && interface != "00000000-0000-0000-c000-000000000046"
    {
        return Err(Stop::NotWritten {
            what: format!(
                "IClassFactory(DirectSound)::CreateInstance: asked for {interface}, and this \
                 factory makes IDirectSound"
            ),
            caller: 0,
        });
    }
    let object = com::create(ctx, &DIRECT_SOUND, ComState::None).map_err(Stop::Fault)?;
    ctx.mem.write_u32(args[2], object).map_err(Stop::Fault)?;
    ctx.log.line(&format!(
        "dsound created at {object:#010x} by its class factory"
    ));
    Ok(S_OK)
}

fn lock_server(_ctx: &mut Ctx<'_>, _this: u32, _args: &[u32]) -> Result<u32, Stop> {
    // Nothing is ever unloaded here, so a server that is asked to stay is
    // already staying.
    Ok(S_OK)
}

/// `IDirectSound`, in slot order.
pub static DIRECT_SOUND: Interface = Interface {
    name: "IDirectSound",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        method("CreateSoundBuffer", 3, create_buffer),
        method("GetCaps", 1, caps),
        method("DuplicateSoundBuffer", 2, duplicate),
        method("SetCooperativeLevel", 2, ok),
        method("Compact", 0, ok),
        method("GetSpeakerConfig", 1, speaker_config),
        method("SetSpeakerConfig", 1, ok),
        method("Initialize", 1, ok),
    ],
};

/// `IDirectSoundBuffer`, in slot order.
pub static DIRECT_SOUND_BUFFER: Interface = Interface {
    name: "IDirectSoundBuffer",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        method("GetCaps", 1, buffer_caps),
        method("GetCurrentPosition", 2, position),
        method("GetFormat", 3, get_format),
        method("GetVolume", 1, |ctx, this, args| {
            let volume = buffer(ctx, this).map(|b| b.volume as u32);
            write_word(ctx, args[0], volume)
        }),
        method("GetPan", 1, |ctx, this, args| {
            let pan = buffer(ctx, this).map(|b| b.pan as u32);
            write_word(ctx, args[0], pan)
        }),
        method("GetFrequency", 1, |ctx, this, args| {
            let rate = buffer(ctx, this).and_then(|b| b.rate());
            write_word(ctx, args[0], rate)
        }),
        method("GetStatus", 1, status),
        method("Initialize", 2, ok),
        method("Lock", 7, lock),
        method("Play", 3, play),
        // It moves where it plays from, so a voice starts again from there.
        method("SetCurrentPosition", 1, |ctx, this, args| {
            change(ctx, this, false, |b| {
                b.offset = args[0].min(b.bytes);
                b.part = 0;
            })
        }),
        method("SetFormat", 1, set_format),
        method("SetVolume", 1, |ctx, this, args| {
            let vol = (args[0] as i32).clamp(-10_000, 0);
            let identity = ctx.state.com.identity(this);
            if ctx.state.dmusic.is_bound_dsound_buffer(identity) {
                let now_nanos = ctx.declared_millis().saturating_mul(1_000_000);
                ctx.state.mixer.midi_volume(
                    now_nanos,
                    &*ctx.mem,
                    super::dmusic::dsound_volume_to_synth_attenuation(vol),
                );
            }
            change(ctx, this, true, |b| b.volume = vol)
        }),
        method("SetPan", 1, |ctx, this, args| {
            change(ctx, this, true, |b| {
                b.pan = (args[0] as i32).clamp(-10_000, 10_000)
            })
        }),
        // DSBFREQUENCY_ORIGINAL, zero, is the format's own rate.
        method("SetFrequency", 1, |ctx, this, args| {
            change(ctx, this, true, |b| {
                b.frequency = (args[0] != 0).then_some(args[0])
            })
        }),
        method("Stop", 0, stop_buffer),
        method("Unlock", 4, ok),
        method("Restore", 0, ok),
    ],
};

/// `IDirectSound3DListener`: where the one who hears is, on the primary buffer.
pub static DIRECT_SOUND_3D_LISTENER: Interface = Interface {
    name: "IDirectSound3DListener",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        method("GetAllParameters", 1, |ctx, _, args| {
            let at = args[0];
            if at == 0 || ctx.mem.read_u32(at).map_err(Stop::Fault)? != 64 {
                return Ok(DSERR_INVALIDPARAM);
            }
            let listener = ctx.state.sound.listener;
            write_vector(ctx, at + 4, listener.position)?;
            write_vector(ctx, at + 16, [0.0, 0.0, 0.0])?;
            write_vector(ctx, at + 28, listener.front)?;
            write_vector(ctx, at + 40, listener.top)?;
            write_float(ctx, at + 52, listener.distance_factor)?;
            write_float(ctx, at + 56, listener.rolloff_factor)?;
            write_float(ctx, at + 60, listener.doppler_factor)?;
            Ok(S_OK)
        }),
        method("GetDistanceFactor", 1, |ctx, _, args| {
            let value = ctx.state.sound.listener.distance_factor;
            write_float(ctx, args[0], value)
        }),
        method("GetDopplerFactor", 1, |ctx, _, args| {
            let value = ctx.state.sound.listener.doppler_factor;
            write_float(ctx, args[0], value)
        }),
        method("GetOrientation", 2, |ctx, _, args| {
            let Listener { front, top, .. } = ctx.state.sound.listener;
            write_vector(ctx, args[0], front)?;
            write_vector(ctx, args[1], top)
        }),
        method("GetPosition", 1, |ctx, _, args| {
            let value = ctx.state.sound.listener.position;
            write_vector(ctx, args[0], value)
        }),
        method("GetRolloffFactor", 1, |ctx, _, args| {
            let value = ctx.state.sound.listener.rolloff_factor;
            write_float(ctx, args[0], value)
        }),
        wall("GetVelocity", 1),
        // SetAllParameters(listener, apply): every value at once, from a
        // `DS3DLISTENER` as dsound.h lays it out: its size, then position,
        // velocity, front and top, then the distance, rolloff and Doppler
        // factors. The velocity is dropped, as `SetVelocity` drops it: the
        // mix makes no Doppler shift. Refused with `DSERR_INVALIDPARAM`, and
        // nothing kept, as DirectSound documents it: another size, an apply
        // that is neither `DS3D_IMMEDIATE` nor `DS3D_DEFERRED`, a distance
        // factor that is not above zero, or a rolloff or Doppler factor
        // outside 0 to 10 (`DS3D_MINROLLOFFFACTOR` to `DS3D_MAXDOPPLERFACTOR`).
        // LEGO Chess sets its listener this way as its sound comes up, and so
        // would Alpha Team's A3D on a renderer no run of it takes (`a3dapi.dll`
        // 0x1001FD34, #149).
        method("SetAllParameters", 2, |ctx, _, args| {
            let (at, apply) = (args[0], args[1]);
            let read = |o: u32| ctx.mem.read_u32(at + o).map_err(Stop::Fault);
            if at == 0 || apply > 1 || read(0)? != 64 {
                return Ok(DSERR_INVALIDPARAM);
            }
            let f = |o: u32| read(o).map(float);
            let vector = |o: u32| -> Result<[f32; 3], Stop> { Ok([f(o)?, f(o + 4)?, f(o + 8)?]) };
            let listener = Listener {
                position: vector(4)?,
                front: vector(28)?,
                top: vector(40)?,
                distance_factor: f(52)?,
                rolloff_factor: f(56)?,
                doppler_factor: f(60)?,
            };
            let factor = 0.0..=10.0;
            if !(listener.distance_factor > 0.0
                && factor.contains(&listener.rolloff_factor)
                && factor.contains(&listener.doppler_factor))
            {
                return Ok(DSERR_INVALIDPARAM);
            }
            ctx.state.sound.listener = listener;
            Ok(S_OK)
        }),
        method("SetDistanceFactor", 2, |ctx, _, args| {
            ctx.state.sound.listener.distance_factor = float(args[0]);
            Ok(S_OK)
        }),
        method("SetDopplerFactor", 2, |ctx, _, args| {
            ctx.state.sound.listener.doppler_factor = float(args[0]);
            Ok(S_OK)
        }),
        method("SetOrientation", 7, |ctx, _, args| {
            let listener = &mut ctx.state.sound.listener;
            listener.front = [float(args[0]), float(args[1]), float(args[2])];
            listener.top = [float(args[3]), float(args[4]), float(args[5])];
            Ok(S_OK)
        }),
        method("SetPosition", 4, |ctx, _, args| {
            ctx.state.sound.listener.position = [float(args[0]), float(args[1]), float(args[2])];
            Ok(S_OK)
        }),
        method("SetRolloffFactor", 2, |ctx, _, args| {
            ctx.state.sound.listener.rolloff_factor = float(args[0]);
            Ok(S_OK)
        }),
        // How fast the listener moves is for the Doppler shift, which the mix
        // does not make.
        method("SetVelocity", 4, ok),
        // Deferred or not, a listener's settings are kept when they are made;
        // a sound takes them when it starts.
        method("CommitDeferredSettings", 0, ok),
    ],
};

/// `IDirectSound3DBuffer`: where a sound is, on its own buffer.
pub static DIRECT_SOUND_3D_BUFFER: Interface = Interface {
    name: "IDirectSound3DBuffer",
    methods: &[
        QUERY_INTERFACE,
        ADD_REF,
        RELEASE,
        wall("GetAllParameters", 1),
        wall("GetConeAngles", 2),
        wall("GetConeOrientation", 1),
        wall("GetConeOutsideVolume", 1),
        method("GetMaxDistance", 1, |ctx, this, args| {
            let value = place(ctx, this).map(|p| p.max_distance.to_bits());
            write_word(ctx, args[0], value)
        }),
        method("GetMinDistance", 1, |ctx, this, args| {
            let value = place(ctx, this).map(|p| p.min_distance.to_bits());
            write_word(ctx, args[0], value)
        }),
        method("GetMode", 1, |ctx, this, args| {
            let value = place(ctx, this).map(|p| p.mode.to_ds());
            write_word(ctx, args[0], value)
        }),
        method("GetPosition", 1, |ctx, this, args| match place(ctx, this) {
            Some(p) => write_vector(ctx, args[0], p.position),
            None => Ok(DSERR_INVALIDCALL),
        }),
        wall("GetVelocity", 1),
        wall("SetAllParameters", 2),
        // ponytail: directional sound cone attenuation is not applied in
        // `weights()` (every listener hears the omnidirectional gain); add cone
        // storage + attenuation in `Place` if a title relies on narrow cones.
        // Miles's DirectSound3D providers set default cone angles, orientation,
        // and outside volume on every 3D sample, and LEGO Island sets outside
        // volume to DSBVOLUME_MIN (#119, #429).
        method("SetConeAngles", 3, |ctx, this, args| {
            let (inside, outside, apply) = (args[0], args[1], args[2]);
            if inside > 360 || outside > 360 || inside > outside || apply > 1 {
                return Ok(DSERR_INVALIDPARAM);
            }
            with_place(ctx, this, |_| {})
        }),
        method("SetConeOrientation", 4, |ctx, this, args| {
            let (x, y, z) = (float(args[0]), float(args[1]), float(args[2]));
            if args[3] > 1 || (x == 0.0 && y == 0.0 && z == 0.0) {
                return Ok(DSERR_INVALIDPARAM);
            }
            with_place(ctx, this, |_| {})
        }),
        method("SetConeOutsideVolume", 2, |ctx, this, _args| {
            with_place(ctx, this, |_| {})
        }),
        method("SetMaxDistance", 2, |ctx, this, args| {
            with_place(ctx, this, |p| p.max_distance = float(args[0]))
        }),
        method("SetMinDistance", 2, |ctx, this, args| {
            with_place(ctx, this, |p| p.min_distance = float(args[0]))
        }),
        method("SetMode", 2, |ctx, this, args| {
            let Some(mode) = Mode::from_ds(args[0]) else {
                return Ok(DSERR_INVALIDPARAM);
            };
            with_place(ctx, this, |p| p.mode = mode)
        }),
        method("SetPosition", 4, |ctx, this, args| {
            with_place(ctx, this, |p| {
                p.position = [float(args[0]), float(args[1]), float(args[2])];
            })
        }),
        // For the Doppler shift, which the mix does not make.
        method("SetVelocity", 4, ok),
    ],
};

pub static INTERFACES: &[&Interface] = &[
    &CLASS_FACTORY,
    &DIRECT_SOUND,
    &DIRECT_SOUND_BUFFER,
    &DIRECT_SOUND_3D_LISTENER,
    &DIRECT_SOUND_3D_BUFFER,
];

/// A `D3DVALUE` passed on the stack.
fn float(word: u32) -> f32 {
    f32::from_bits(word)
}

fn write_float(ctx: &mut Ctx<'_>, at: u32, value: f32) -> Result<u32, Stop> {
    write_word(ctx, at, Some(value.to_bits()))
}

/// Write an answer through a pointer the guest passed: a null pointer, or no
/// buffer to answer about, is the call's own refusal.
fn write_word(ctx: &mut Ctx<'_>, at: u32, value: Option<u32>) -> Result<u32, Stop> {
    let Some(value) = value else {
        return Ok(DSERR_INVALIDCALL);
    };
    if at == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    ctx.mem.write_u32(at, value).map_err(Stop::Fault)?;
    Ok(S_OK)
}

fn write_vector(ctx: &mut Ctx<'_>, at: u32, v: [f32; 3]) -> Result<u32, Stop> {
    if at == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    for (i, c) in v.iter().enumerate() {
        ctx.mem
            .write_u32(at + 4 * i as u32, c.to_bits())
            .map_err(Stop::Fault)?;
    }
    Ok(S_OK)
}

const DSBCAPS_PRIMARYBUFFER: u32 = 0x1;
const DSBCAPS_LOCHARDWARE: u32 = 0x4;
const DSBCAPS_LOCSOFTWARE: u32 = 0x8;
const DSBCAPS_CTRL3D: u32 = 0x10;

/// Synthetic frame-aligned ring size reported for `DSBCAPS_PRIMARYBUFFER`
/// buffers (`dwBufferBytes == 0` at creation per the DirectSound spec): 32 KiB
/// (~372 ms at 22,050 Hz stereo 16-bit), matching Windows 98 SE primary mix
/// buffers so guest latency probes succeed without perturbing heap allocations.
const PRIMARY_RING_BYTES: u32 = 32_768;

impl Buffer {
    fn new(store: u32, bytes: u32, flags: u32, format: Option<Format>) -> Self {
        Self {
            store,
            bytes,
            flags,
            format,
            volume: 0,
            pan: 0,
            frequency: None,
            looping: false,
            started: None,
            offset: 0,
            part: 0,
            place: (flags & DSBCAPS_CTRL3D != 0).then(Place::default),
            cached_millis: u64::MAX,
            cached_at: 0,
            cached_playing: false,
        }
    }

    fn invalidate_cache(&mut self) {
        self.cached_millis = u64::MAX;
    }

    /// Cached version of [`Buffer::progress`], invalidated on any mutation
    /// that can affect playback position or state.
    fn progress_cached(&mut self, millis: u64) -> (u32, bool) {
        if millis != u64::MAX && self.cached_millis == millis {
            return (self.cached_at, self.cached_playing);
        }
        let (at, playing) = self.progress(millis);
        if millis != u64::MAX {
            self.cached_millis = millis;
            self.cached_at = at;
            self.cached_playing = playing;
        }
        (at, playing)
    }

    /// The rate it plays at.
    fn rate(&self) -> Option<u32> {
        let format = self.format.as_ref()?;
        Some(self.frequency.unwrap_or(format.rate).max(1))
    }

    /// How many bytes one of its frames takes.
    fn align(&self) -> u32 {
        self.format
            .as_ref()
            .map_or(1, |f| u32::from(f.block_align.max(1)))
    }

    /// How far past `offset` it has played by a declared millisecond, in
    /// thousandths of a frame, while it plays.
    fn played(&self, millis: u64) -> Option<u64> {
        let (started, rate) = (self.started?, self.rate()?);
        Some(millis.saturating_sub(started) * u64::from(rate) + self.part)
    }

    /// Where it is in its bytes at a declared millisecond, and whether it is
    /// still playing. A sound that has played to its end is stopped, back at
    /// its beginning, as DirectSound leaves it.
    fn progress(&self, millis: u64) -> (u32, bool) {
        let Some(played) = self.played(millis) else {
            return (self.offset, self.started.is_some());
        };
        let at = u64::from(self.offset) + played / 1000 * u64::from(self.align());
        let len = u64::from(self.bytes.max(1));
        if self.looping {
            ((at % len) as u32, true)
        } else if at >= len {
            (0, false)
        } else {
            (at as u32, true)
        }
    }

    /// Bring its state up to a declared millisecond: where it is, to the part
    /// of a frame, and whether it has stopped by playing to its end. Only a
    /// change to how it plays does this. Until #99 it rounded the part away,
    /// and a buffer changed while it played went on a frame behind.
    fn settle(&mut self, millis: u64) {
        if let Some(played) = self.played(millis) {
            let (at, playing) = self.progress(millis);
            self.part = if playing { played % 1000 } else { 0 };
            self.offset = at;
            self.started = playing.then_some(millis);
            self.invalidate_cache();
        }
    }
}

fn buffer<'a>(ctx: &'a mut Ctx<'_>, this: u32) -> Option<&'a mut Buffer> {
    let identity = ctx.state.com.identity(this);
    ctx.state.sound.buffers.get_mut(&identity)
}

fn place(ctx: &mut Ctx<'_>, this: u32) -> Option<Place> {
    buffer(ctx, this).and_then(|b| b.place)
}

fn with_place(ctx: &mut Ctx<'_>, this: u32, change: impl FnOnce(&mut Place)) -> Result<u32, Stop> {
    match buffer(ctx, this).and_then(|b| b.place.as_mut()) {
        Some(place) => {
            change(place);
            Ok(S_OK)
        }
        // A 3D face on a buffer made without 3D.
        None => Ok(DSERR_INVALIDCALL),
    }
}

fn caps(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    // The declared machine's audio hardware: enough voices for anything on the
    // roster, and no hardware mixing, because the mixer is written here.
    let at = args[0];
    if at != 0 {
        let size = ctx.mem.read_u32(at).map_err(Stop::Fault)?.max(4);
        for offset in (4..size.min(0x100)).step_by(4) {
            ctx.mem.write_u32(at + offset, 0).map_err(Stop::Fault)?;
        }
        // DSCAPS_PRIMARY16BIT | DSCAPS_PRIMARYSTEREO (#93).
        ctx.mem
            .write_u32(at + 4, 0x0000_000a)
            .map_err(Stop::Fault)?;
    }
    Ok(S_OK)
}

fn buffer_caps(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    // IDirectSoundBuffer::GetCaps(lpDSBufferCaps): fills DSBCAPS (20 bytes).
    const DSBCAPS_SIZE: u32 = 20;
    let at = args[0];
    if at == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    let size = ctx.mem.read_u32(at).map_err(Stop::Fault)?;
    if size != DSBCAPS_SIZE {
        return Ok(DSERR_INVALIDPARAM);
    }
    let Some((flags, bytes)) = buffer(ctx, this).map(|b| (b.flags, b.bytes)) else {
        return Ok(DSERR_INVALIDCALL);
    };
    let reported_bytes = if flags & DSBCAPS_PRIMARYBUFFER != 0 && bytes == 0 {
        PRIMARY_RING_BYTES
    } else {
        bytes
    };
    ctx.mem
        .write_u32(at + 4, (flags & !DSBCAPS_LOCHARDWARE) | DSBCAPS_LOCSOFTWARE)
        .map_err(Stop::Fault)?;
    ctx.mem
        .write_u32(at + 8, reported_bytes)
        .map_err(Stop::Fault)?;
    ctx.mem.write_u32(at + 12, 0).map_err(Stop::Fault)?;
    ctx.mem.write_u32(at + 16, 0).map_err(Stop::Fault)?;
    Ok(S_OK)
}

fn speaker_config(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    // DSSPEAKER_STEREO (#93).
    write_word(ctx, args[0], Some(4))
}

/// A `WAVEFORMATEX` in guest memory. PCM's is sixteen bytes and says nothing
/// of its extra bytes; another format's is eighteen and says how many follow.
fn read_format(ctx: &Ctx<'_>, at: u32) -> Result<Format, Stop> {
    let tag = ctx.mem.slice(at, 2).map_err(Stop::Fault)?;
    let len = if u16::from_le_bytes([tag[0], tag[1]]) == 1 {
        16
    } else {
        let extra = ctx.mem.slice(at + 16, 2).map_err(Stop::Fault)?;
        18 + usize::from(u16::from_le_bytes([extra[0], extra[1]]))
    };
    let bytes = ctx.mem.slice(at, len).map_err(Stop::Fault)?;
    Format::parse(bytes).map_err(|e| Stop::NotWritten {
        what: format!("IDirectSound: {e}"),
        caller: 0,
    })
}

fn create_buffer(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    // CreateSoundBuffer(descriptor, out, outer). A DSBUFFERDESC: size, flags,
    // how many bytes the guest wants to write into, and its format.
    let (at, out) = (args[0], args[1]);
    if at == 0 || out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    let flags = ctx.mem.read_u32(at + 4).map_err(Stop::Fault)?;
    let bytes = ctx.mem.read_u32(at + 8).map_err(Stop::Fault)?;
    let format_at = ctx.mem.read_u32(at + 16).map_err(Stop::Fault)?;
    let primary = flags & DSBCAPS_PRIMARYBUFFER != 0;
    let format = match (primary, format_at) {
        (true, _) => None,
        // A secondary buffer with no format is the call's own refusal.
        (false, 0) => return Ok(DSERR_INVALIDPARAM),
        (false, at) => Some(read_format(ctx, at)?),
    };
    let store_bytes = bytes.max(4);
    let (store, reused) = ctx.state.sound_pool.alloc(&mut ctx.state.heap, store_bytes);
    if store == 0 {
        return Ok(DSERR_OUTOFMEMORY);
    }
    if reused {
        ctx.mem
            .slice_mut(store, store_bytes as usize)
            .map_err(Stop::Fault)?
            .fill(0);
    }
    let object = com::create(ctx, &DIRECT_SOUND_BUFFER, ComState::Sound).map_err(Stop::Fault)?;
    ctx.mem.write_u32(out, object).map_err(Stop::Fault)?;
    ctx.state
        .sound
        .buffers
        .insert(object, Buffer::new(store, bytes, flags, format));
    Ok(S_OK)
}

fn duplicate(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    // DuplicateSoundBuffer(original, out): the same bytes, played on their own
    // from the beginning.
    let out = args[1];
    if out == 0 {
        return Ok(DSERR_INVALIDPARAM);
    }
    let Some(template) = buffer(ctx, args[0]).cloned() else {
        return Ok(DSERR_INVALIDCALL);
    };
    let object = com::create(ctx, &DIRECT_SOUND_BUFFER, ComState::Sound).map_err(Stop::Fault)?;
    ctx.mem.write_u32(out, object).map_err(Stop::Fault)?;
    let copy = Buffer {
        started: None,
        offset: 0,
        part: 0,
        looping: false,
        cached_millis: u64::MAX,
        cached_at: 0,
        cached_playing: false,
        ..template
    };
    ctx.state.sound.buffers.insert(object, copy);
    Ok(S_OK)
}

/// Reclaim a DirectSound buffer's mixer voice and sample store once every COM
/// face sharing `identity` reaches zero references (COM faces are reclaimed by
/// `com::release_ref`, #385).
pub(crate) fn reclaim_buffer(ctx: &mut Ctx<'_>, identity: u32) {
    let nanos = ctx.clock_millis * 1_000_000;
    ctx.state.mixer.stop(identity, nanos);
    if ctx.state.dmusic.bound_dsound_buffer == identity {
        ctx.state.dmusic.bound_dsound_buffer = 0;
    }
    if let Some(removed) = ctx.state.sound.buffers.remove(&identity) {
        if !ctx
            .state
            .sound
            .buffers
            .values()
            .any(|b| b.store == removed.store)
        {
            ctx.state.mixer.catch_up(nanos, &*ctx.mem);
            ctx.state.sound_pool.free(&ctx.state.heap, removed.store);
        }
    }
}

fn position(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    // GetCurrentPosition(play, write). A buffer's cursors derive from the
    // declared clock, never from a device: a title that waits for one to move
    // must see it move by the same amount on every run (ADR-0003). The
    // primary buffer, which has no bytes of its own, runs at the mix's rate.
    let millis = ctx.clock_millis;
    let Some(b) = buffer(ctx, this) else {
        return Ok(DSERR_INVALIDCALL);
    };
    let at = if b.format.is_some() {
        b.progress_cached(millis).0
    } else {
        let ring = if b.bytes == 0 {
            PRIMARY_RING_BYTES
        } else {
            b.bytes
        };
        ((frame_at(millis * 1_000_000) * 4) % u64::from(ring)) as u32
    };
    for out in [args[0], args[1]] {
        if out != 0 {
            ctx.mem.write_u32(out, at).map_err(Stop::Fault)?;
        }
    }
    Ok(S_OK)
}

fn status(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    // GetStatus(out): whether it plays, and whether round and round.
    let millis = ctx.clock_millis;
    let word = buffer(ctx, this).map(|b| match (b.progress_cached(millis).1, b.looping) {
        (false, _) => 0,
        (true, false) => DSBSTATUS_PLAYING,
        (true, true) => DSBSTATUS_PLAYING | DSBSTATUS_LOOPING,
    });
    write_word(ctx, args[0], word)
}

fn lock(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    // Lock(offset, bytes, out1, len1, out2, len2, flags). The guest is handed
    // real guest memory to write its samples into, which is what the mixer
    // reads as it plays: what a title streams into a buffer already playing
    // is heard when the mix gets to it.
    const DSBLOCK_FROMWRITECURSOR: u32 = 0x1;
    const DSBLOCK_ENTIREBUFFER: u32 = 0x2;
    ctx.state
        .mixer
        .catch_up(ctx.clock_millis * 1_000_000, &*ctx.mem);
    let Some((store, bytes)) = buffer(ctx, this).map(|b| (b.store, b.bytes)) else {
        return Ok(DSERR_INVALIDCALL);
    };
    if args[6] & DSBLOCK_FROMWRITECURSOR != 0 {
        return Err(Stop::NotWritten {
            what: "IDirectSoundBuffer::Lock: from the write cursor".to_owned(),
            caller: 0,
        });
    }
    // The whole buffer is every byte of it, from the offset given.
    let wanted = if args[6] & DSBLOCK_ENTIREBUFFER != 0 {
        bytes
    } else {
        args[1]
    };
    let offset = args[0].min(bytes);
    let (first, second) = runs(offset, wanted, bytes, args[4] != 0);
    ctx.mem
        .write_u32(args[2], store + offset)
        .map_err(Stop::Fault)?;
    ctx.mem.write_u32(args[3], first).map_err(Stop::Fault)?;
    if args[4] != 0 {
        let at = if second > 0 { store } else { 0 };
        ctx.mem.write_u32(args[4], at).map_err(Stop::Fault)?;
    }
    if args[5] != 0 {
        ctx.mem.write_u32(args[5], second).map_err(Stop::Fault)?;
    }
    Ok(S_OK)
}

/// The two runs a lock hands out: from the offset to as far as was asked or
/// the buffer's end, and then what was asked past the end, from the buffer's
/// start. A caller that gave nowhere to put a second run gets a lock that
/// stops at the end. A title streaming through a looping buffer writes the
/// rest of its chunk into the second run and goes on from past it, so a lock
/// that left the second run empty would lose a second of every lap of a
/// one-second buffer (#92).
fn runs(offset: u32, wanted: u32, bytes: u32, second: bool) -> (u32, u32) {
    let first = wanted.min(bytes - offset);
    let wrapped = if second {
        (wanted - first).min(offset)
    } else {
        0
    };
    (first, wrapped)
}

/// Decibels, in hundredths, as a gain.
fn gain(hundredths: i32) -> f64 {
    if hundredths <= -10_000 {
        return 0.0;
    }
    maths::pow2(f64::from(hundredths) / 2000.0 * std::f64::consts::LOG2_10)
}

/// How loud a buffer is on each side: its volume and pan, and for a 3D
/// buffer how far it is and on which side of the listener.
fn weights(buffer: &Buffer, listener: &Listener) -> (f64, f64) {
    let volume = gain(buffer.volume);
    let (mut left, mut right) = (
        volume * gain(-buffer.pan.max(0)),
        volume * gain(buffer.pan.min(0)),
    );
    let Some(place) = buffer.place.filter(|p| p.mode != Mode::Disabled) else {
        return (left, right);
    };
    // Where the sound is from the listener, in the listener's own axes.
    let (relative, across) = match place.mode {
        Mode::HeadRelative => (place.position, [1.0, 0.0, 0.0]),
        _ => (
            std::array::from_fn(|i| place.position[i] - listener.position[i]),
            super::scene::cross(listener.top, listener.front),
        ),
    };
    let dot = |a: [f32; 3], b: [f32; 3]| f64::from(a[0] * b[0] + a[1] * b[1] + a[2] * b[2]);
    let distance = dot(relative, relative).sqrt();
    // Past the minimum distance a sound falls off as the minimum over the
    // distance, to the power of the rolloff: twice the rolloff, twice as
    // fast; and past the maximum distance it falls off no further.
    let min = f64::from(place.min_distance.max(f32::MIN_POSITIVE));
    let far = distance.clamp(min, f64::from(place.max_distance).max(min));
    let falloff = maths::pow2(f64::from(listener.rolloff_factor) * maths::log2(min / far));
    let side = if distance > 0.0 {
        let across = super::scene::normalise(across).unwrap_or([1.0, 0.0, 0.0]);
        (dot(relative, across) / distance).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    left *= falloff * (1.0 - side).min(1.0);
    right *= falloff * (1.0 + side).min(1.0);
    (left, right)
}

fn play(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    // Play(reserved, priority, flags): from where the buffer is, round and
    // round when DSBPLAY_LOOPING asks. A buffer already playing only takes
    // the flag, and goes on from where it is.
    const DSBPLAY_LOOPING: u32 = 0x1;
    let looping = args[2] & DSBPLAY_LOOPING != 0;
    let millis = ctx.clock_millis;
    let Some(b) = buffer(ctx, this) else {
        return Ok(DSERR_INVALIDCALL);
    };
    let playing = b.progress_cached(millis).1;
    if playing && b.looping == looping {
        return Ok(S_OK);
    }
    b.settle(millis);
    b.looping = looping;
    b.started = Some(millis);
    b.invalidate_cache();
    start_voice(ctx, this, playing)
}

/// Put a playing buffer's sound in the mixer, from where it is now: from
/// where the buffer is, or, when it goes on, from just where its voice has
/// got to.
///
/// ponytail: its volume, pan and position are taken when it starts, so a
/// title moving a 3D sound while it plays is heard where it last started; a
/// sound moved while it plays wants the mixer to weigh it as it goes.
fn start_voice(ctx: &mut Ctx<'_>, this: u32, go_on: bool) -> Result<u32, Stop> {
    let identity = ctx.state.com.identity(this);
    let millis = ctx.clock_millis;
    let listener = ctx.state.sound.listener;
    let Some(b) = ctx.state.sound.buffers.get(&identity).cloned() else {
        return Ok(DSERR_INVALIDCALL);
    };
    // The primary buffer plays the mix; it has nothing of its own.
    let (Some(format), Some(rate), Some(_)) = (b.format.as_ref(), b.rate(), b.started) else {
        return Ok(S_OK);
    };
    // A DirectSound buffer holds PCM, and nothing else.
    let pcm = Pcm::new(b.store, b.bytes, format, rate, weights(&b, &listener)).map_err(|e| {
        Stop::NotWritten {
            what: format!("IDirectSoundBuffer: {e}"),
            caller: 0,
        }
    })?;
    let nanos = millis * 1_000_000;
    if go_on {
        ctx.state.mixer.go_on(identity, pcm, nanos, b.looping);
    } else {
        let first = u64::from(b.offset / b.align());
        ctx.state
            .mixer
            .play_buffer(identity, pcm, first, nanos, b.looping);
    }
    Ok(S_OK)
}

fn stop_buffer(ctx: &mut Ctx<'_>, this: u32, _args: &[u32]) -> Result<u32, Stop> {
    let identity = ctx.state.com.identity(this);
    let millis = ctx.clock_millis;
    if let Some(b) = buffer(ctx, this) {
        b.settle(millis);
        b.started = None;
        // Stopped, it is at a byte, and plays again from that byte.
        b.part = 0;
        b.invalidate_cache();
    }
    ctx.state.mixer.stop(identity, millis * 1_000_000);
    Ok(S_OK)
}

/// Change something about a buffer; one that is playing goes on from where
/// it is, changed, unless the change moves where it plays from.
fn change(
    ctx: &mut Ctx<'_>,
    this: u32,
    go_on: bool,
    edit: impl FnOnce(&mut Buffer),
) -> Result<u32, Stop> {
    let millis = ctx.clock_millis;
    let Some(b) = buffer(ctx, this) else {
        return Ok(DSERR_INVALIDCALL);
    };
    b.settle(millis);
    edit(b);
    b.invalidate_cache();
    if b.started.is_some() {
        b.started = Some(millis);
        return start_voice(ctx, this, go_on);
    }
    Ok(S_OK)
}

fn set_format(ctx: &mut Ctx<'_>, _this: u32, args: &[u32]) -> Result<u32, Stop> {
    // SetFormat(format): the primary buffer's, which is what a card would
    // play the mix at. Remember it so GetFormat answers accurately.
    let format = read_format(ctx, args[0])?;
    ctx.log.line(&format!(
        "dsound primary format {} Hz, {} channels, {} bits",
        format.rate, format.channels, format.bits
    ));
    ctx.state.sound.primary_format = Some(format);
    Ok(S_OK)
}

fn get_format(ctx: &mut Ctx<'_>, this: u32, args: &[u32]) -> Result<u32, Stop> {
    // GetFormat(lpwfxFormat, dwSizeAllocated, lpdwSizeWritten).
    let (out, size, written_at) = (args[0], args[1], args[2]);
    let Some(b) = ctx.state.sound.buffers.get(&ctx.state.com.identity(this)) else {
        return Ok(DSERR_INVALIDCALL);
    };
    let fmt = b
        .format
        .as_ref()
        .or(ctx.state.sound.primary_format.as_ref());
    let (tag, channels, rate, bits, block_align) = match fmt {
        Some(f) => (f.tag, f.channels, f.rate, f.bits, f.block_align),
        None => (1u16, 2u16, 22_050u32, 16u16, 4u16),
    };
    const WAVEFORMATEX_SIZE: u32 = 18;
    if out == 0 {
        if written_at != 0 {
            ctx.mem
                .write_u32(written_at, WAVEFORMATEX_SIZE)
                .map_err(Stop::Fault)?;
        }
        return Ok(S_OK);
    }
    if size < 16 {
        return Ok(0x8007_0057); // DSERR_INVALIDPARAM
    }
    let avg_bytes = rate.saturating_mul(u32::from(block_align));
    ctx.mem.write_u16(out, tag).map_err(Stop::Fault)?;
    ctx.mem.write_u16(out + 2, channels).map_err(Stop::Fault)?;
    ctx.mem.write_u32(out + 4, rate).map_err(Stop::Fault)?;
    ctx.mem.write_u32(out + 8, avg_bytes).map_err(Stop::Fault)?;
    ctx.mem
        .write_u16(out + 12, block_align)
        .map_err(Stop::Fault)?;
    ctx.mem.write_u16(out + 14, bits).map_err(Stop::Fault)?;
    let wrote = if size >= WAVEFORMATEX_SIZE {
        ctx.mem.write_u16(out + 16, 0).map_err(Stop::Fault)?;
        WAVEFORMATEX_SIZE
    } else {
        16
    };
    if written_at != 0 {
        ctx.mem.write_u32(written_at, wrote).map_err(Stop::Fault)?;
    }
    Ok(S_OK)
}

#[cfg(test)]
mod tests {
    use super::{gain, runs, weights, Buffer, Listener, Place};
    use crate::sound::Format;

    fn mono_16bit(rate: u32) -> Format {
        Format {
            tag: 1,
            channels: 1,
            rate,
            block_align: 2,
            bits: 16,
            coefficients: Vec::new(),
        }
    }

    #[test]
    fn a_buffer_is_where_the_declared_clock_has_played_it_to() {
        // Two seconds of mono sixteen-bit is 88200 bytes.
        let mut b = Buffer::new(0, 88_200, 0, Some(mono_16bit(22_050)));
        b.started = Some(1_000);
        assert_eq!(b.progress(1_500), (22_050, true), "half a second in");
        // Played to its end, it is stopped and back at its beginning.
        b.settle(4_000);
        assert_eq!((b.offset, b.started), (0, None));
        b.started = Some(1_000);
        b.looping = true;
        assert_eq!(b.progress(4_000), (44_100, true), "a loop goes round");
    }

    #[test]
    fn a_change_while_it_plays_leaves_it_on_the_same_sample() {
        let mut b = Buffer::new(0, 88_200, 0, Some(mono_16bit(22_050)));
        b.started = Some(1_000);
        let unchanged = b.clone();
        // Nineteen milliseconds is 418.95 frames and one more is 22.05: the
        // parts each would round away make a frame between them.
        b.settle(1_019);
        b.volume = -1_000;
        assert_eq!(b.progress(1_020), unchanged.progress(1_020));
        assert_eq!(b.progress(1_020), (882, true), "441 frames in");
    }

    #[test]
    fn a_lock_past_the_end_goes_on_from_the_start() {
        // Alpha Team's one-second stream buffer, locked as it was on #92.
        assert_eq!(runs(82_288, 11_728, 88_200, true), (5_912, 5_816));
        assert_eq!(runs(88_196, 11_732, 88_200, true), (4, 11_728));
        // With nowhere to put a second run, the lock stops at the end.
        assert_eq!(runs(82_288, 11_728, 88_200, false), (5_912, 0));
        // And one that does not reach the end is one run.
        assert_eq!(runs(1_000, 11_728, 88_200, true), (11_728, 0));
    }

    #[test]
    fn volume_pan_and_distance_weigh_each_side() {
        assert_eq!(gain(0), 1.0);
        assert!(
            (gain(-2000) - 0.1).abs() < 1e-9,
            "twenty decibels is a tenth"
        );
        assert_eq!(gain(-10_000), 0.0);

        let mut listener = Listener::default();
        let mut b = Buffer::new(0, 0, super::DSBCAPS_CTRL3D, Some(mono_16bit(22_050)));
        // To the right of a listener looking down z: only the right side.
        b.place = Some(Place {
            position: [2.0, 0.0, 0.0],
            ..Place::default()
        });
        let (left, right) = weights(&b, &listener);
        assert_eq!(left, 0.0);
        assert!(
            (right - 0.5).abs() < 1e-9,
            "twice the minimum distance is half as loud"
        );
        listener.rolloff_factor = 2.0;
        let (_, right) = weights(&b, &listener);
        assert!(
            (right - 0.25).abs() < 1e-9,
            "twice the rolloff, twice as fast"
        );
    }

    #[test]
    fn buffer_progress_cache_hits_and_invalidates_on_every_mutation() {
        // Two seconds of mono 16-bit PCM = 88,200 bytes (44,100 bytes/sec).
        let mut b = Buffer::new(0, 88_200, 0, Some(mono_16bit(22_050)));
        assert_eq!(b.cached_millis, u64::MAX);

        // Millis 0 must not collide with the invalid sentinel.
        assert_eq!(b.progress_cached(0), (0, false));
        assert_eq!(b.cached_millis, 0);

        // Start playback and invalidate cache.
        b.started = Some(1_000);
        b.invalidate_cache();
        assert_eq!(b.progress_cached(1_500), (22_050, true));
        assert_eq!(b.cached_millis, 1_500);
        assert_eq!(b.cached_at, 22_050);
        assert!(b.cached_playing);

        // Second call at the same millisecond serves from cache.
        assert_eq!(b.progress_cached(1_500), (22_050, true));

        // Advancing millis updates the cache.
        assert_eq!(b.progress_cached(1_750), b.progress(1_750));
        assert_eq!(b.cached_millis, 1_750);

        // Mutating offset + invalidating yields the new position at the same millis.
        b.offset = 44_100;
        b.part = 0;
        b.started = Some(1_750);
        b.invalidate_cache();
        assert_eq!(b.progress_cached(1_750), (44_100, true));

        // Mutating frequency + invalidating updates progress rate.
        b.frequency = Some(44_100);
        b.invalidate_cache();
        assert_eq!(b.progress_cached(2_000), b.progress(2_000));
        assert_eq!(b.progress_cached(2_000), (66_150, true));

        // Settle invalidates the cache.
        b.settle(2_000);
        assert_eq!(b.cached_millis, u64::MAX);
        assert_eq!(b.progress_cached(2_000), (66_150, true));

        // Looping toggle + invalidation past buffer end switches from stopped to wrapped.
        assert_eq!(b.progress_cached(5_000), (0, false));
        b.looping = true;
        b.invalidate_cache();
        assert_eq!(b.progress_cached(5_000), b.progress(5_000));
        assert!(b.progress_cached(5_000).1);

        // Stopping + invalidating returns stopped at the same millis.
        b.started = None;
        b.invalidate_cache();
        assert_eq!(b.progress_cached(5_000), (66_150, false));

        // Sentinel boundary millis = u64::MAX never corrupts cache state.
        assert_eq!(b.progress_cached(u64::MAX), b.progress(u64::MAX));
        assert_eq!(b.cached_millis, 5_000);
    }

    fn write_pcm_buffer_desc(
        ctx: &mut super::Ctx<'_>,
        fmt_at: u32,
        desc_at: u32,
        bytes: u32,
        flags: u32,
    ) {
        use crate::guest::GuestMem;
        // WAVEFORMATEX: PCM (1), mono (1), 22050 Hz, 44100 B/s, block_align 2, 16-bit.
        ctx.mem.write_u16(fmt_at, 1).unwrap();
        ctx.mem.write_u16(fmt_at + 2, 1).unwrap();
        ctx.mem.write_u32(fmt_at + 4, 22_050).unwrap();
        ctx.mem.write_u32(fmt_at + 8, 44_100).unwrap();
        ctx.mem.write_u16(fmt_at + 12, 2).unwrap();
        ctx.mem.write_u16(fmt_at + 14, 16).unwrap();
        ctx.mem.write_u16(fmt_at + 16, 0).unwrap();

        // DSBUFFERDESC: size 20, flags, bytes, reserved 0, lpwfxFormat.
        ctx.mem.write_u32(desc_at, 20).unwrap();
        ctx.mem.write_u32(desc_at + 4, flags).unwrap();
        ctx.mem.write_u32(desc_at + 8, bytes).unwrap();
        ctx.mem.write_u32(desc_at + 12, 0).unwrap();
        ctx.mem.write_u32(desc_at + 16, fmt_at).unwrap();
    }

    #[test]
    fn released_buffers_reuse_sound_pool_and_com_slots_without_small_block_hijacking() {
        use super::{buffer, create_buffer, lock, make, play};
        use crate::com::{release_ref, S_OK};
        use crate::guest::heap::HEAP_BASE;
        use crate::guest::GuestMem;
        use crate::win32::tests::with_test_ctx;

        with_test_ctx(HEAP_BASE as usize + 0x0200_0000, |ctx| {
            let ds = make(ctx).unwrap();
            let fmt_at = ctx.state.heap.alloc(32);
            let desc_at = ctx.state.heap.alloc(32);
            let out_at = ctx.state.heap.alloc(8);
            let lock_out = ctx.state.heap.alloc(32);

            // Verify best-fit 2x cap: pooling 16,384 B and 180,224 B lets
            // 11,432 B pick 16,384 B, while a 1,024 B SFX never hijacks 180,224 B.
            write_pcm_buffer_desc(ctx, fmt_at, desc_at, 16_384, 0xe0);
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let b16 = ctx.mem.read_u32(out_at).unwrap();
            let s16 = buffer(ctx, b16).unwrap().store;
            write_pcm_buffer_desc(ctx, fmt_at, desc_at, 180_224, 0xe0);
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let b180 = ctx.mem.read_u32(out_at).unwrap();
            let s180 = buffer(ctx, b180).unwrap().store;
            assert_eq!(release_ref(ctx, b16), 0);
            assert_eq!(release_ref(ctx, b180), 0);

            write_pcm_buffer_desc(ctx, fmt_at, desc_at, 11_432, 0xe0);
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let b11 = ctx.mem.read_u32(out_at).unwrap();
            assert_eq!(buffer(ctx, b11).unwrap().store, s16);
            write_pcm_buffer_desc(ctx, fmt_at, desc_at, 1_024, 0xe0);
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let b1 = ctx.mem.read_u32(out_at).unwrap();
            assert_ne!(
                buffer(ctx, b1).unwrap().store,
                s180,
                "tiny buffer must not hijack 180 KiB pooled buffer"
            );
            assert_eq!(release_ref(ctx, b11), 0);
            assert_eq!(release_ref(ctx, b1), 0);

            // Warm up peak SFX size classes before recording baseline.
            for &sz in &[34_472u32, 11_432, 9_640] {
                write_pcm_buffer_desc(ctx, fmt_at, desc_at, sz, 0xe0);
                assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
                let b = ctx.mem.read_u32(out_at).unwrap();
                assert_eq!(release_ref(ctx, b), 0);
            }

            let base_live = ctx.state.heap.live_bytes();
            let base_extent = ctx.state.heap.extent();
            let base_com = ctx.state.com.primary_objects().count();
            let mut long_lived_small = Vec::new();

            let sizes = [34_472u32, 11_432, 9_640, 24_576, 16_384];
            for i in 0..5_000u32 {
                let bytes = sizes[(i as usize) % sizes.len()];
                write_pcm_buffer_desc(ctx, fmt_at, desc_at, bytes, 0xe0);
                assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
                let buf = ctx.mem.read_u32(out_at).unwrap();
                assert_eq!(
                    lock(
                        ctx,
                        buf,
                        &[0, 0, lock_out, lock_out + 4, lock_out + 8, lock_out + 12, 2],
                    )
                    .unwrap(),
                    S_OK
                );
                let ptr = ctx.mem.read_u32(lock_out).unwrap();
                let len = ctx.mem.read_u32(lock_out + 4).unwrap();
                assert_ne!(ptr, 0, "iteration {i}: buffer store must be non-null");
                assert_eq!(len, bytes);
                assert_eq!(
                    ctx.mem.read_u32(ptr).unwrap(),
                    0,
                    "iteration {i}: reused sound buffer must be zeroed"
                );
                ctx.mem.write_u32(ptr, 0xdead_beef ^ i).unwrap();

                if i % 10 == 0 {
                    assert_eq!(play(ctx, buf, &[0, 0, 0]).unwrap(), S_OK);
                    ctx.clock_millis += 10;
                    let _ = ctx.state.mixer.due(ctx.clock_millis * 1_000_000, &*ctx.mem);
                }
                if i % 250 == 0 {
                    long_lived_small.push(ctx.state.heap.alloc(16));
                }
                if i % 25 == 0 {
                    let tmp = ctx.state.heap.alloc(16);
                    assert!(ctx.state.heap.free(tmp));
                }

                assert_eq!(release_ref(ctx, buf), 0);
            }

            let small_bytes = long_lived_small.len() as u32 * 16;
            assert_eq!(ctx.state.sound.buffer_count(), 0);
            assert_eq!(ctx.state.mixer.active_voice_count(), 0);
            assert_eq!(ctx.state.com.primary_objects().count(), base_com);
            assert_eq!(
                ctx.state.heap.live_bytes(),
                base_live + small_bytes,
                "live heap must grow only by explicit long-lived small allocs ({small_bytes} B)"
            );
            assert!(
                ctx.state.heap.extent() <= base_extent + small_bytes + 64 * 1024,
                "heap extent grew from {base_extent:#x} to {:#x}",
                ctx.state.heap.extent()
            );
        });
    }

    #[test]
    fn duplicate_3d_faces_oom_and_snap_preserve_sound_buffer_lifetimes() {
        use super::{
            buffer, create_buffer, duplicate, make, play, DIRECT_SOUND_3D_BUFFER,
            DIRECT_SOUND_3D_LISTENER, DSERR_INVALIDPARAM, DSERR_OUTOFMEMORY,
        };
        use crate::com::{face, release_ref, S_OK};
        use crate::guest::heap::HEAP_BASE;
        use crate::guest::GuestMem;
        use crate::snap::{Reader, Snap, Visitor, Writer};
        use crate::win32::tests::with_test_ctx;
        use crate::win32::State;

        with_test_ctx(HEAP_BASE as usize + 0x0200_0000, |ctx| {
            let ds = make(ctx).unwrap();
            let fmt_at = ctx.state.heap.alloc(32);
            let desc_at = ctx.state.heap.alloc(32);
            let out_at = ctx.state.heap.alloc(8);

            // Null pointers return DSERR_INVALIDPARAM; OOM returns DSERR_OUTOFMEMORY
            // without inserting a null-store buffer or overwriting `out`.
            assert_eq!(
                create_buffer(ctx, ds, &[0, out_at, 0]).unwrap(),
                DSERR_INVALIDPARAM
            );
            assert_eq!(
                create_buffer(ctx, ds, &[desc_at, 0, 0]).unwrap(),
                DSERR_INVALIDPARAM
            );
            assert_eq!(duplicate(ctx, ds, &[0, 0]).unwrap(), DSERR_INVALIDPARAM);
            ctx.mem.write_u32(out_at, 0x1122_3344).unwrap();
            write_pcm_buffer_desc(ctx, fmt_at, desc_at, 0x3000_0000, 0xe0);
            assert_eq!(
                create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(),
                DSERR_OUTOFMEMORY
            );
            assert_eq!(ctx.mem.read_u32(out_at).unwrap(), 0x1122_3344);
            assert_eq!(ctx.state.sound.buffer_count(), 0);

            // DuplicateSoundBuffer shares store until last sibling releases, and
            // mixer catches up before pooling so played audio is preserved bit-exact.
            let bytes = 4_410u32;
            write_pcm_buffer_desc(ctx, fmt_at, desc_at, bytes, 0xe0);
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let orig = ctx.mem.read_u32(out_at).unwrap();
            let orig_store = buffer(ctx, orig).unwrap().store;
            ctx.mem
                .slice_mut(orig_store, bytes as usize)
                .unwrap()
                .fill(0x11);
            let sample_val = i16::from_le_bytes([0x11, 0x11]);

            assert_eq!(duplicate(ctx, ds, &[orig, out_at]).unwrap(), S_OK);
            let dup = ctx.mem.read_u32(out_at).unwrap();

            ctx.clock_millis = 0;
            assert_eq!(play(ctx, orig, &[0, 0, 0]).unwrap(), S_OK);
            ctx.clock_millis = 50;
            assert_eq!(release_ref(ctx, orig), 0);

            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let other = ctx.mem.read_u32(out_at).unwrap();
            assert_ne!(
                buffer(ctx, other).unwrap().store,
                orig_store,
                "store must stay live while duplicate holds it"
            );

            ctx.clock_millis = 80;
            assert_eq!(release_ref(ctx, dup), 0);
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let reused = ctx.mem.read_u32(out_at).unwrap();
            let reused_store = buffer(ctx, reused).unwrap().store;
            assert_eq!(
                reused_store, orig_store,
                "orig_store reclaimed after dup release"
            );
            ctx.mem
                .slice_mut(reused_store, bytes as usize)
                .unwrap()
                .fill(0x77);
            let mixed: Vec<i16> = ctx
                .state
                .mixer
                .due(80_000_000, &*ctx.mem)
                .into_iter()
                .flatten()
                .collect();
            assert!(
                mixed.contains(&sample_val),
                "mixer must have preserved orig's samples before store reuse"
            );
            assert!(
                !mixed.contains(&i16::from_le_bytes([0x77, 0x77])),
                "overwritten reused store must not bleed into already-stopped voice"
            );
            assert_eq!(release_ref(ctx, other), 0);
            assert_eq!(release_ref(ctx, reused), 0);
            assert_eq!(release_ref(ctx, reused), 0);

            // Multi-face refcounting: IDirectSoundBuffer + IDirectSound3DBuffer
            // (both release orders) and primary + IDirectSound3DListener.
            let com_before = ctx.state.com.primary_objects().count();
            let rel3d = DIRECT_SOUND_3D_BUFFER.method(2).unwrap().run;
            let rel_listener = DIRECT_SOUND_3D_LISTENER.method(2).unwrap().run;

            write_pcm_buffer_desc(ctx, fmt_at, desc_at, 2_048, 0x10);
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let buf_a = ctx.mem.read_u32(out_at).unwrap();
            let face_a = face(ctx, buf_a, &DIRECT_SOUND_3D_BUFFER).unwrap();
            assert_eq!(release_ref(ctx, buf_a), 0);
            assert_eq!(ctx.state.sound.buffer_count(), 1);
            assert_eq!(rel3d(ctx, face_a, &[]).unwrap(), 0);
            assert_eq!(ctx.state.sound.buffer_count(), 0);
            assert_eq!(ctx.state.com.primary_objects().count(), com_before);

            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let buf_b = ctx.mem.read_u32(out_at).unwrap();
            let face_b = face(ctx, buf_b, &DIRECT_SOUND_3D_BUFFER).unwrap();
            assert_eq!(rel3d(ctx, face_b, &[]).unwrap(), 0);
            assert_eq!(ctx.state.sound.buffer_count(), 1);
            assert_eq!(release_ref(ctx, buf_b), 0);
            assert_eq!(ctx.state.sound.buffer_count(), 0);
            assert_eq!(ctx.state.com.primary_objects().count(), com_before);

            write_pcm_buffer_desc(ctx, fmt_at, desc_at, 0, 0x1 | 0x10);
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let primary = ctx.mem.read_u32(out_at).unwrap();
            let listener = face(ctx, primary, &DIRECT_SOUND_3D_LISTENER).unwrap();
            assert_eq!(release_ref(ctx, primary), 0);
            assert_eq!(ctx.state.sound.buffer_count(), 1);
            assert_eq!(rel_listener(ctx, listener, &[]).unwrap(), 0);
            assert_eq!(ctx.state.sound.buffer_count(), 0);
            assert_eq!(ctx.state.com.primary_objects().count(), com_before);

            // LLSNAP v2 State::snap round-trip preserves sound_pool cleanly.
            let mut writer = Writer::new();
            ctx.state.snap(&mut writer);
            let mut restored = State::new();
            let mut reader = Reader::new(&writer.out);
            restored.snap(&mut reader);
            assert!(!reader.failed(), "State::snap read failed");
            assert_eq!(reader.remaining(), 0, "State::snap must consume all bytes");
            assert_eq!(
                restored.sound_pool.alloc(&mut restored.heap, 2_048),
                ctx.state.sound_pool.alloc(&mut ctx.state.heap, 2_048),
                "restored sound_pool must hand back the exact same pooled store"
            );
        });
    }

    #[test]
    fn directsound_enumerate_and_primary_set_get_format_round_trip_and_snap() {
        use super::{create_buffer, get_format, make, set_format, Sounds};
        use crate::com::S_OK;
        use crate::guest::heap::HEAP_BASE;
        use crate::guest::GuestMem;
        use crate::snap::{Reader, Snap, Visitor, Writer};
        use crate::win32::tests::with_test_ctx;

        with_test_ctx(HEAP_BASE as usize + 0x10_0000, |ctx| {
            let enum_a = crate::win32::find("DSOUND", "DirectSoundEnumerateA")
                .expect("DSOUND!DirectSoundEnumerateA");
            assert_eq!((enum_a.run)(ctx, &[0x4010, 0x33]).unwrap(), S_OK);
            let (cb, args) = ctx
                .call_guest
                .take()
                .expect("DirectSoundEnumerateA callback");
            assert_eq!(cb, 0x4010);
            assert_eq!(args.len(), 4);
            assert_eq!(args[0], 0);
            assert_eq!(args[3], 0x33);

            let ds = make(ctx).unwrap();
            let desc_at = ctx.state.heap.alloc(20);
            let out_at = ctx.state.heap.alloc(4);
            ctx.mem.write_u32(desc_at, 20).unwrap();
            ctx.mem.write_u32(desc_at + 4, 0x1).unwrap(); // DSBCAPS_PRIMARYBUFFER
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let primary = ctx.mem.read_u32(out_at).unwrap();

            // Write 44,100 Hz stereo 16-bit PCM WAVEFORMATEX.
            let fmt_in = ctx.state.heap.alloc(18);
            ctx.mem.write_u16(fmt_in, 1).unwrap();
            ctx.mem.write_u16(fmt_in + 2, 2).unwrap();
            ctx.mem.write_u32(fmt_in + 4, 44_100).unwrap();
            ctx.mem.write_u32(fmt_in + 8, 176_400).unwrap();
            ctx.mem.write_u16(fmt_in + 12, 4).unwrap();
            ctx.mem.write_u16(fmt_in + 14, 16).unwrap();
            ctx.mem.write_u16(fmt_in + 16, 0).unwrap();
            assert_eq!(set_format(ctx, primary, &[fmt_in]).unwrap(), S_OK);

            let fmt_out = ctx.state.heap.alloc(18);
            let written = ctx.state.heap.alloc(4);
            assert_eq!(
                get_format(ctx, primary, &[fmt_out, 18, written]).unwrap(),
                S_OK
            );
            assert_eq!(ctx.mem.read_u32(written).unwrap(), 18);
            assert_eq!(ctx.mem.read_u16(fmt_out).unwrap(), 1);
            assert_eq!(ctx.mem.read_u16(fmt_out + 2).unwrap(), 2);
            assert_eq!(ctx.mem.read_u32(fmt_out + 4).unwrap(), 44_100);
            assert_eq!(ctx.mem.read_u16(fmt_out + 14).unwrap(), 16);

            // Sounds::snap preserves primary_format.
            let mut w = Writer::new();
            ctx.state.sound.snap(&mut w);
            let mut restored = Sounds::default();
            let mut r = Reader::new(&w.out);
            restored.snap(&mut r);
            assert!(!r.failed());
            assert_eq!(restored.primary_format, ctx.state.sound.primary_format);
        });
    }

    #[test]
    fn buffer_get_caps_reports_dsbcaps_and_3d_cone_orientation_succeeds() {
        use super::{
            create_buffer, make, DIRECT_SOUND_3D_BUFFER, DIRECT_SOUND_BUFFER, DSERR_INVALIDCALL,
            DSERR_INVALIDPARAM,
        };
        use crate::com::{face, S_OK};
        use crate::guest::heap::HEAP_BASE;
        use crate::guest::GuestMem;
        use crate::win32::tests::with_test_ctx;

        with_test_ctx(HEAP_BASE as usize + 0x10_0000, |ctx| {
            let ds = make(ctx).unwrap();
            let fmt_at = ctx.state.heap.alloc(32);
            let desc_at = ctx.state.heap.alloc(32);
            let out_at = ctx.state.heap.alloc(4);
            let caps_at = ctx.state.heap.alloc(20);

            // Secondary 3D buffer of 16,384 bytes (DSBCAPS_CTRL3D | DSBCAPS_CTRLVOLUME | DSBCAPS_LOCHARDWARE = 0x94).
            write_pcm_buffer_desc(ctx, fmt_at, desc_at, 16_384, 0x94);
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let buf = ctx.mem.read_u32(out_at).unwrap();
            let get_caps = DIRECT_SOUND_BUFFER.methods[3].run;

            // NULL or dwSize != 20 fails with DSERR_INVALIDPARAM.
            assert_eq!(get_caps(ctx, buf, &[0]).unwrap(), DSERR_INVALIDPARAM);
            for bad_size in [16u32, 24] {
                ctx.mem.write_u32(caps_at, bad_size).unwrap();
                assert_eq!(get_caps(ctx, buf, &[caps_at]).unwrap(), DSERR_INVALIDPARAM);
            }

            ctx.mem.write_u32(caps_at, 20).unwrap();
            assert_eq!(get_caps(ctx, buf, &[caps_at]).unwrap(), S_OK);
            // DSBCAPS_LOCHARDWARE (0x4) cleared; DSBCAPS_LOCSOFTWARE (0x8) set.
            assert_eq!(ctx.mem.read_u32(caps_at + 4).unwrap(), 0x98);
            assert_eq!(ctx.mem.read_u32(caps_at + 8).unwrap(), 16_384);
            assert_eq!(ctx.mem.read_u32(caps_at + 12).unwrap(), 0);
            assert_eq!(ctx.mem.read_u32(caps_at + 16).unwrap(), 0);

            // IDirectSound3DBuffer::SetConeOrientation & SetConeAngles on 3D buffer succeed.
            let ds3d = face(ctx, buf, &DIRECT_SOUND_3D_BUFFER).unwrap();
            let set_cone_angles = DIRECT_SOUND_3D_BUFFER.methods[13].run;
            assert_eq!(set_cone_angles(ctx, ds3d, &[360, 360, 0]).unwrap(), S_OK);
            assert_eq!(
                set_cone_angles(ctx, ds3d, &[180, 90, 0]).unwrap(),
                DSERR_INVALIDPARAM
            );
            assert_eq!(
                set_cone_angles(ctx, ds3d, &[0, 361, 0]).unwrap(),
                DSERR_INVALIDPARAM
            );
            assert_eq!(
                set_cone_angles(ctx, ds3d, &[90, 180, 2]).unwrap(),
                DSERR_INVALIDPARAM
            );
            let set_cone_orient = DIRECT_SOUND_3D_BUFFER.methods[14].run;
            let fwd = 1.0f32.to_bits();
            assert_eq!(set_cone_orient(ctx, ds3d, &[0, 0, fwd, 0]).unwrap(), S_OK);
            // Invalid apply mode (> 1) or zero vector -> DSERR_INVALIDPARAM.
            assert_eq!(
                set_cone_orient(ctx, ds3d, &[0, 0, fwd, 2]).unwrap(),
                DSERR_INVALIDPARAM
            );
            assert_eq!(
                set_cone_orient(ctx, ds3d, &[0, 0, 0, 0]).unwrap(),
                DSERR_INVALIDPARAM
            );

            // Non-3D buffer -> DSERR_INVALIDCALL.
            write_pcm_buffer_desc(ctx, fmt_at, desc_at, 4_096, 0x80);
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let buf2d = ctx.mem.read_u32(out_at).unwrap();
            assert_eq!(
                set_cone_orient(ctx, buf2d, &[0, 0, fwd, 0]).unwrap(),
                DSERR_INVALIDCALL
            );

            // Buffer::flags survives LLSNAP v2 Sounds::snap round-trip.
            use super::Sounds;
            use crate::snap::{Reader, Snap, Visitor, Writer};
            let mut w = Writer::new();
            ctx.state.sound.snap(&mut w);
            let mut restored = Sounds::default();
            let mut r = Reader::new(&w.out);
            restored.snap(&mut r);
            assert!(!r.failed());
            assert_eq!(r.remaining(), 0);
            assert_eq!(restored.buffers[&buf].flags, 0x94);
            assert_eq!(restored.buffers[&buf2d].flags, 0x80);
        });
    }

    #[test]
    fn primary_buffer_reports_synthetic_ring_size_and_advances_wrapped_position_deterministically()
    {
        use super::{
            create_buffer, make, position, Sounds, DIRECT_SOUND_BUFFER, DSBCAPS_LOCSOFTWARE,
            DSBCAPS_PRIMARYBUFFER,
        };
        use crate::com::S_OK;
        use crate::guest::heap::HEAP_BASE;
        use crate::guest::GuestMem;
        use crate::snap::{Reader, Snap, Visitor, Writer};
        use crate::win32::tests::with_test_ctx;

        with_test_ctx(HEAP_BASE as usize + 0x10_0000, |ctx| {
            let ds = make(ctx).unwrap();
            let desc_at = ctx.state.heap.alloc(20);
            let out_at = ctx.state.heap.alloc(4);
            let caps_at = ctx.state.heap.alloc(20);
            let play_at = ctx.state.heap.alloc(4);
            let write_at = ctx.state.heap.alloc(4);

            // DSBCAPS_PRIMARYBUFFER with dwBufferBytes == 0 (DirectSound spec).
            ctx.mem.write_u32(desc_at, 20).unwrap();
            ctx.mem
                .write_u32(desc_at + 4, DSBCAPS_PRIMARYBUFFER | 0x10)
                .unwrap();
            ctx.mem.write_u32(desc_at + 8, 0).unwrap();
            ctx.mem.write_u32(desc_at + 12, 0).unwrap();
            ctx.mem.write_u32(desc_at + 16, 0).unwrap();
            assert_eq!(create_buffer(ctx, ds, &[desc_at, out_at, 0]).unwrap(), S_OK);
            let primary = ctx.mem.read_u32(out_at).unwrap();

            let get_caps = DIRECT_SOUND_BUFFER.methods[3].run;
            ctx.mem.write_u32(caps_at, 20).unwrap();
            assert_eq!(get_caps(ctx, primary, &[caps_at]).unwrap(), S_OK);
            let reported_flags = ctx.mem.read_u32(caps_at + 4).unwrap();
            let reported_bytes = ctx.mem.read_u32(caps_at + 8).unwrap();
            assert_eq!(
                reported_flags,
                DSBCAPS_PRIMARYBUFFER | 0x10 | DSBCAPS_LOCSOFTWARE
            );
            assert!(
                reported_bytes >= 32_768 && reported_bytes.is_multiple_of(4),
                "primary buffer GetCaps must report a non-zero frame-aligned ring size (got {reported_bytes})"
            );

            // GetCurrentPosition advances on the declared clock and wraps cleanly within reported_bytes.
            ctx.clock_millis = 0;
            assert_eq!(position(ctx, primary, &[play_at, write_at]).unwrap(), S_OK);
            let p0 = ctx.mem.read_u32(play_at).unwrap();
            assert_eq!(p0, 0);

            ctx.clock_millis = 100;
            assert_eq!(position(ctx, primary, &[play_at, write_at]).unwrap(), S_OK);
            let p100 = ctx.mem.read_u32(play_at).unwrap();
            assert!(p100 > p0 && p100 < reported_bytes, "p100={p100}");
            assert_eq!(p100 % 4, 0);

            ctx.clock_millis = 2_000;
            assert_eq!(position(ctx, primary, &[play_at, write_at]).unwrap(), S_OK);
            let p2000 = ctx.mem.read_u32(play_at).unwrap();
            assert!(
                p2000 < reported_bytes && p2000 % 4 == 0,
                "primary position must wrap within reported_bytes ({reported_bytes}), got {p2000}"
            );

            // LLSNAP v2 round-trip preserves primary buffer flags and caps cleanly.
            let mut w = Writer::new();
            ctx.state.sound.snap(&mut w);
            let mut restored = Sounds::default();
            let mut r = Reader::new(&w.out);
            restored.snap(&mut r);
            assert!(!r.failed());
            assert_eq!(r.remaining(), 0);
            assert_eq!(
                restored.buffers[&primary].flags,
                DSBCAPS_PRIMARYBUFFER | 0x10
            );
        });
    }
}
