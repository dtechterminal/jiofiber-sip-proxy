use std::{
    net::{IpAddr, SocketAddr},
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result};
use tokio::{net::UdpSocket, sync::watch, task::JoinHandle};
use uuid::Uuid;

use crate::{
    evs::{self, EvsDecoder, EvsEncoder},
    opus::{OpusDecoder, OpusEncoder},
    sdp::{ALL_MODES, Codec, Description, Side},
};

#[allow(non_upper_case_globals, non_camel_case_types, dead_code)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/amr.rs"));
}

/// Samples in 20 ms at 8 kHz.
pub const FRAME: usize = 160;
/// Speech bytes per frame type (FT 0..=7 speech, 8 SID), RFC 4867 table for AMR.
const NB_BYTES: [usize; 9] = [12, 13, 15, 17, 19, 20, 26, 31, 5];
/// Speech bytes per frame type (FT 0..=8 speech, 9 SID), RFC 4867 table for AMR-WB.
const WB_BYTES: [usize; 10] = [17, 23, 32, 36, 40, 46, 50, 58, 60, 5];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Variant {
    Nb,
    Wb,
}

impl Variant {
    fn of(codec: Codec) -> Option<Self> {
        match codec {
            Codec::Amr { .. } => Some(Self::Nb),
            Codec::AmrWb { .. } => Some(Self::Wb),
            _ => None,
        }
    }

    fn samples(self) -> usize {
        match self {
            Self::Nb => FRAME,
            Self::Wb => 2 * FRAME,
        }
    }

    fn max_mode(self) -> u8 {
        match self {
            Self::Nb => 7,
            Self::Wb => 8,
        }
    }

    fn frame_bytes(self, frame_type: u8) -> Option<usize> {
        match (self, frame_type) {
            (Self::Nb, 0..=8) => Some(NB_BYTES[usize::from(frame_type)]),
            (Self::Wb, 0..=9) => Some(WB_BYTES[usize::from(frame_type)]),
            (_, 14 | 15) => Some(0),
            _ => None,
        }
    }

    /// The highest mode the remote allows, lowered to its codec mode request (CMR)
    /// when it sent one that is allowed.
    fn mode(self, modes: u16, request: Option<u8>) -> u8 {
        let allowed = |mode: u8| mode <= self.max_mode() && modes & (1 << mode) != 0;
        let highest = (0..=self.max_mode()).rev().find(|&mode| allowed(mode));
        let highest = highest.unwrap_or(self.max_mode());
        match request {
            Some(mode) if allowed(mode) && mode < highest => mode,
            _ => highest,
        }
    }
}

/// An AMR-NB or AMR-WB encoder. Its output is one RFC 4867 octet-aligned payload:
/// CMR byte, then the codec's storage-format frame header (which is the ToC entry), then speech.
struct AmrEncoder {
    variant: Variant,
    state: NonNull<std::ffi::c_void>,
}

// The state is an independent library allocation accessed only through &mut self.
unsafe impl Send for AmrEncoder {}

impl AmrEncoder {
    fn new(variant: Variant) -> Result<Self> {
        // The libraries return owned state pointers, or null on allocation failure.
        let state = unsafe {
            match variant {
                Variant::Nb => ffi::Encoder_Interface_init(0),
                Variant::Wb => ffi::E_IF_init(),
            }
        };
        let state = NonNull::new(state).context("creating AMR encoder")?;
        Ok(Self { variant, state })
    }

    fn encode(&mut self, pcm: &[i16], mode: u8) -> Vec<u8> {
        assert_eq!(pcm.len(), self.variant.samples());
        let mut bytes = [0; 64];
        bytes[0] = 0xf0; // CMR=15 means no mode request.
        // Each encoder writes a frame header and at most 60 bytes of speech.
        let n = unsafe {
            match self.variant {
                Variant::Nb => ffi::Encoder_Interface_Encode(
                    self.state.as_ptr(),
                    mode.into(),
                    pcm.as_ptr(),
                    bytes[1..].as_mut_ptr(),
                    0,
                ),
                Variant::Wb => ffi::E_IF_encode(
                    self.state.as_ptr(),
                    mode.into(),
                    pcm.as_ptr(),
                    bytes[1..].as_mut_ptr(),
                    0,
                ),
            }
        };
        let n = usize::try_from(n).unwrap_or(0).min(bytes.len() - 1);
        bytes[1] &= 0x7c; // single frame: F=0, padding bits zero
        bytes[..1 + n].to_vec()
    }
}

impl Drop for AmrEncoder {
    fn drop(&mut self) {
        unsafe {
            match self.variant {
                Variant::Nb => ffi::Encoder_Interface_exit(self.state.as_ptr()),
                Variant::Wb => ffi::E_IF_exit(self.state.as_ptr()),
            }
        }
    }
}

struct AmrDecoder {
    variant: Variant,
    state: NonNull<std::ffi::c_void>,
}

// The state is an independent library allocation accessed only through &mut self.
unsafe impl Send for AmrDecoder {}

/// A decoded AMR payload: PCM at the codec's rate, and the sender's mode request.
struct Decoded {
    pcm: Vec<i16>,
    request: Option<u8>,
}

impl AmrDecoder {
    fn new(variant: Variant) -> Result<Self> {
        let state = unsafe {
            match variant {
                Variant::Nb => ffi::Decoder_Interface_init(),
                Variant::Wb => ffi::D_IF_init(),
            }
        };
        let state = NonNull::new(state).context("creating AMR decoder")?;
        Ok(Self { variant, state })
    }

    /// Decodes an RFC 4867 octet-aligned payload (no CRC, no interleaving).
    fn decode(&mut self, payload: &[u8]) -> Option<Decoded> {
        let (&cmr, entries) = payload.split_first()?;
        let last = entries.iter().take(32).position(|toc| toc & 0x80 == 0)?;
        let (tocs, frames) = entries.split_at(last + 1);
        let lengths = tocs
            .iter()
            .map(|toc| self.variant.frame_bytes((toc >> 3) & 0x0f))
            .collect::<Option<Vec<_>>>()?;
        if lengths.iter().sum::<usize>() != frames.len() {
            return None;
        }
        let samples = self.variant.samples();
        let mut pcm = Vec::with_capacity(tocs.len() * samples);
        let mut offset = 0;
        for (&toc, len) in tocs.iter().zip(lengths) {
            let mut frame = [0; 64];
            frame[0] = toc & 0x7c;
            frame[1..=len].copy_from_slice(&frames[offset..offset + len]);
            offset += len;
            let mut out = [0i16; 2 * FRAME];
            // Bad quality or no speech: let the decoder conceal the frame.
            let bad = i32::from(toc & 4 == 0 || len == 0);
            // The frame length was validated and `out` holds a full 20 ms at either rate.
            unsafe {
                match self.variant {
                    Variant::Nb => ffi::Decoder_Interface_Decode(
                        self.state.as_ptr(),
                        frame.as_ptr(),
                        out.as_mut_ptr(),
                        bad,
                    ),
                    Variant::Wb => {
                        ffi::D_IF_decode(self.state.as_ptr(), frame.as_ptr(), out.as_mut_ptr(), bad)
                    }
                }
            };
            pcm.extend_from_slice(&out[..samples]);
        }
        let request = cmr >> 4;
        Some(Decoded {
            pcm,
            request: (request <= self.variant.max_mode()).then_some(request),
        })
    }
}

impl Drop for AmrDecoder {
    fn drop(&mut self) {
        unsafe {
            match self.variant {
                Variant::Nb => ffi::Decoder_Interface_exit(self.state.as_ptr()),
                Variant::Wb => ffi::D_IF_exit(self.state.as_ptr()),
            }
        }
    }
}

/// Windowed-sinc low-pass at 16 kHz with its cutoff just below 4 kHz: the anti-aliasing
/// filter for 16 → 8 kHz and the image filter for 8 → 16 kHz.
fn lowpass() -> Vec<f32> {
    const TAPS: usize = 63;
    let cutoff = 3_700.0 / 16_000.0;
    let middle = (TAPS - 1) as f64 / 2.0;
    let mut taps: Vec<f64> = (0..TAPS)
        .map(|n| {
            let x = n as f64 - middle;
            let sinc = if x == 0.0 {
                2.0 * cutoff
            } else {
                (std::f64::consts::TAU * cutoff * x).sin() / (std::f64::consts::PI * x)
            };
            let phase = std::f64::consts::TAU * n as f64 / (TAPS - 1) as f64;
            sinc * (0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos())
        })
        .collect();
    let gain: f64 = taps.iter().sum();
    taps.iter_mut().for_each(|tap| *tap /= gain);
    taps.into_iter().map(|tap| tap as f32).collect()
}

/// Converts between 8 kHz and 16 kHz by a factor of two, keeping filter state across calls.
struct Resampler {
    up: bool,
    taps: Vec<f32>,
    history: Vec<f32>,
    phase: bool,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Option<Self> {
        let up = match (from, to) {
            (8_000, 16_000) => true,
            (16_000, 8_000) => false,
            _ => return None,
        };
        let taps = lowpass();
        Some(Self {
            up,
            history: vec![0.0; taps.len()],
            taps,
            phase: false,
        })
    }

    fn step(&mut self, sample: f32) -> f32 {
        self.history.rotate_left(1);
        *self.history.last_mut().unwrap() = sample;
        self.history
            .iter()
            .zip(self.taps.iter().rev())
            .map(|(x, h)| x * h)
            .sum()
    }

    fn process(&mut self, input: &[i16]) -> Vec<i16> {
        let clamp = |value: f32| value.round().clamp(-32768.0, 32767.0) as i16;
        let mut out = Vec::with_capacity(if self.up {
            2 * input.len()
        } else {
            input.len() / 2 + 1
        });
        for &sample in input {
            if self.up {
                // Zero-stuff, filter, and restore the energy lost to the inserted zeros.
                let first = self.step(f32::from(sample));
                let second = self.step(0.0);
                out.extend([clamp(2.0 * first), clamp(2.0 * second)]);
            } else {
                let filtered = self.step(f32::from(sample));
                if !self.phase {
                    out.push(clamp(filtered));
                }
                self.phase = !self.phase;
            }
        }
        out
    }
}

/// The PCM rate `codec` is decoded to or encoded from in a pipe whose other end is `other`.
/// EVS and Opus meet at 48 kHz, so super-wideband audio passes between them; Opus otherwise
/// runs at the other codec's rate, so no resampling is needed on its side.
fn pcm_rate(codec: Codec, other: Codec) -> u32 {
    match (codec, other) {
        (Codec::Evs { .. } | Codec::Opus, Codec::Evs { .. } | Codec::Opus) => 48_000,
        (Codec::Opus, other) => other.clock(),
        (codec, _) => codec.clock(),
    }
}

/// Converts a timestamp distance between RTP clocks (or PCM rates). All the rates used
/// here are 8, 16 or 48 kHz, so one divides the other.
fn rescale(value: u32, from: u32, to: u32) -> u32 {
    if to >= from {
        value.wrapping_mul(to / from)
    } else {
        value / (from / to)
    }
}

enum Decoder {
    Amr(AmrDecoder),
    Evs(EvsDecoder),
    Opus(OpusDecoder),
}

impl Decoder {
    fn new(codec: Codec, rate: u32) -> Result<Option<Self>> {
        Ok(match codec {
            Codec::Evs { hf_only, .. } => Some(Self::Evs(EvsDecoder::new(hf_only, rate)?)),
            Codec::Opus => Some(Self::Opus(OpusDecoder::new(rate)?)),
            _ => Variant::of(codec)
                .map(AmrDecoder::new)
                .transpose()?
                .map(Self::Amr),
        })
    }
}

enum Encoder {
    Amr(AmrEncoder),
    Evs(EvsEncoder),
    Opus(OpusEncoder),
}

impl Encoder {
    fn new(codec: Codec, rate: u32) -> Result<Option<Self>> {
        Ok(match codec {
            Codec::Evs { hf_only, .. } => {
                let bitrate = codec.evs_rate().context("no EVS rate to send")?;
                let band = match codec.evs_band() {
                    0 => evs::Band::Narrow,
                    1 => evs::Band::Wide,
                    _ => evs::Band::SuperWide,
                };
                Some(Self::Evs(EvsEncoder::new(bitrate, band, hf_only, rate)?))
            }
            Codec::Opus => Some(Self::Opus(OpusEncoder::new(rate)?)),
            _ => Variant::of(codec)
                .map(AmrEncoder::new)
                .transpose()?
                .map(Self::Amr),
        })
    }
}

/// One media direction that needs decoding: audio is decoded to PCM, resampled to the
/// destination rate and re-encoded in 20 ms frames on a continuous destination timeline.
/// The PCM rates (see `pcm_rate`) can differ from the RTP clocks, as Opus's always does.
struct Pipe {
    from: Codec,
    to: Codec,
    to_rate: u32,
    decoder: Option<Decoder>,
    encoder: Option<Encoder>,
    resampler: Option<Resampler>,
    pcm: Vec<i16>,
    start: u32,
    marker: bool,
    origin: Option<(u32, u32)>,
    primed: bool,
}

/// What one received packet produced: the sender's AMR mode request, and packets to send
/// as (marker, timestamp, payload).
struct Output {
    request: Option<u8>,
    packets: Vec<(bool, u32, Vec<u8>)>,
}

impl Pipe {
    fn new(from: Codec, to: Codec) -> Result<Self> {
        let from_rate = pcm_rate(from, to);
        let to_rate = pcm_rate(to, from);
        Ok(Self {
            from,
            to,
            to_rate,
            decoder: Decoder::new(from, from_rate)?,
            encoder: Encoder::new(to, to_rate)?,
            resampler: Resampler::new(from_rate, to_rate),
            pcm: Vec::new(),
            start: 0,
            marker: true,
            origin: None,
            primed: false,
        })
    }

    fn frame(&self) -> usize {
        // 20 ms at the destination PCM rate.
        self.to_rate as usize / 50
    }

    /// Feeds one received packet, encoding with the far end's mode `request` when it is
    /// allowed. Returns `None` when the payload cannot be decoded.
    fn push(&mut self, packet: &Packet<'_>, request: Option<u8>) -> Option<Output> {
        let mut cmr = None;
        let pcm = match self.from {
            Codec::Pcmu => packet.payload.iter().copied().map(ulaw_to_pcm).collect(),
            Codec::Pcma => packet.payload.iter().copied().map(alaw_to_pcm).collect(),
            Codec::L16 => packet
                .payload
                .chunks_exact(2)
                .map(|pair| i16::from_be_bytes([pair[0], pair[1]]))
                .collect(),
            Codec::Amr { .. } | Codec::AmrWb { .. } | Codec::Evs { .. } | Codec::Opus => {
                match self.decoder.as_mut()? {
                    Decoder::Amr(decoder) => {
                        let decoded = decoder.decode(packet.payload)?;
                        cmr = decoded.request;
                        decoded.pcm
                    }
                    Decoder::Evs(decoder) => decoder.decode(packet.payload)?,
                    Decoder::Opus(decoder) => decoder.decode(packet.payload)?,
                }
            }
        };
        let pcm = match &mut self.resampler {
            Some(resampler) => resampler.process(&pcm),
            None => pcm,
        };
        // Place the audio on the destination timeline. Any jump in the source timestamps,
        // or a marker, starts a new talkspurt there; buffered samples before it are dropped.
        let (source, destination) = *self.origin.get_or_insert((packet.ts, packet.ts));
        let elapsed = rescale(
            packet.ts.wrapping_sub(source),
            self.from.clock(),
            self.to.clock(),
        );
        let position = destination.wrapping_add(elapsed);
        let buffered = rescale(self.pcm.len() as u32, self.to_rate, self.to.clock());
        if !self.primed || position != self.start.wrapping_add(buffered) {
            self.pcm.clear();
            self.start = position;
            self.marker = true;
            self.primed = true;
        }
        self.marker |= packet.marker;
        self.pcm.extend(pcm);
        let mut out = Vec::new();
        let frame = self.frame();
        let ticks = self.to.clock() / 50;
        let mut consumed = 0;
        while self.pcm.len() - consumed >= frame {
            let chunk = &self.pcm[consumed..consumed + frame];
            let payload = match self.to {
                Codec::Pcmu => chunk.iter().copied().map(pcm_to_ulaw).collect(),
                Codec::Pcma => chunk.iter().copied().map(pcm_to_alaw).collect(),
                Codec::L16 => chunk
                    .iter()
                    .flat_map(|sample| sample.to_be_bytes())
                    .collect(),
                Codec::Amr { modes } | Codec::AmrWb { modes } => {
                    let Some(Encoder::Amr(encoder)) = self.encoder.as_mut() else {
                        unreachable!("AMR destination has an AMR encoder");
                    };
                    let mode = encoder.variant.mode(modes, request);
                    let mut chunk = chunk.to_vec();
                    chunk.resize(encoder.variant.samples(), 0);
                    encoder.encode(&chunk, mode)
                }
                Codec::Evs { .. } => {
                    let Some(Encoder::Evs(encoder)) = self.encoder.as_mut() else {
                        unreachable!("EVS destination has an EVS encoder");
                    };
                    encoder.encode(chunk)
                }
                Codec::Opus => {
                    let Some(Encoder::Opus(encoder)) = self.encoder.as_mut() else {
                        unreachable!("Opus destination has an Opus encoder");
                    };
                    encoder.encode(chunk)
                }
            };
            out.push((self.marker, self.start, payload));
            self.marker = false;
            self.start = self.start.wrapping_add(ticks);
            consumed += frame;
        }
        self.pcm.drain(..consumed);
        Some(Output {
            request: cmr,
            packets: out,
        })
    }
}

/// Per-call media counters, printed when the call's relay stops.
#[derive(Default)]
struct Stats {
    upstream_in: AtomicU64,
    upstream_undecodable: AtomicU64,
    upstream_out: AtomicU64,
    local_in: AtomicU64,
    local_out: AtomicU64,
    codecs: Mutex<Vec<String>>,
}

impl Stats {
    fn note(&self, label: String) {
        let mut codecs = self.codecs.lock().unwrap();
        if codecs.last() != Some(&label) {
            codecs.push(label);
        }
    }

    fn summary(&self) -> Option<String> {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        if load(&self.upstream_in) + load(&self.local_in) == 0 {
            return None;
        }
        Some(format!(
            "Call media: IMS in {} ({} undecodable), IMS out {}, local in {}, local out {}; codecs {}",
            load(&self.upstream_in),
            load(&self.upstream_undecodable),
            load(&self.upstream_out),
            load(&self.local_in),
            load(&self.local_out),
            self.codecs.lock().unwrap().join(" then "),
        ))
    }
}

fn describe(codec: Codec) -> String {
    match codec {
        Codec::Opus => "Opus".to_owned(),
        Codec::Evs { .. } => match codec.evs_rate() {
            Some(rate) => format!("EVS ({:.1} kbit/s sent)", f64::from(rate) / 1000.0),
            None => "EVS".to_owned(),
        },
        Codec::Amr { modes } | Codec::AmrWb { modes } if modes != ALL_MODES => {
            let modes = (0..9)
                .filter(|mode| modes & (1 << mode) != 0)
                .map(|mode: u8| mode.to_string())
                .collect::<Vec<_>>()
                .join(",");
            format!("{} (mode-set {modes})", codec.name())
        }
        _ => codec.name().to_owned(),
    }
}

pub fn pcm_to_ulaw(sample: i16) -> u8 {
    let sign = if sample < 0 { 0x80 } else { 0 };
    let magnitude = sample.unsigned_abs().min(32635) + 0x84;
    let exponent = (15 - magnitude.leading_zeros()).saturating_sub(7) as u8;
    !(sign | (exponent << 4) | ((magnitude >> (exponent + 3)) as u8 & 0x0f))
}

pub fn ulaw_to_pcm(byte: u8) -> i16 {
    let byte = !byte;
    let exponent = (byte >> 4) & 7;
    let mantissa = i16::from(byte & 15);
    let sample = ((mantissa << 3) + 0x84) << exponent;
    if byte & 0x80 == 0 {
        sample - 0x84
    } else {
        0x84 - sample
    }
}

fn pcm_to_alaw(sample: i16) -> u8 {
    let magnitude = (if sample < 0 { !sample } else { sample }) as u16;
    let exponent = (15 - (magnitude | 1).leading_zeros()).saturating_sub(7) as u8;
    let mantissa = (magnitude >> (exponent.max(1) + 3)) as u8 & 0x0f;
    (if sample < 0 { 0x55 } else { 0xd5 }) ^ (exponent << 4) ^ mantissa
}

fn alaw_to_pcm(byte: u8) -> i16 {
    let byte = byte ^ 0x55;
    let exponent = (byte >> 4) & 7;
    let mantissa = i16::from(byte & 15) << 4;
    let sample = if exponent == 0 {
        mantissa + 8
    } else {
        (mantissa + 0x108) << (exponent - 1)
    };
    if byte & 0x80 == 0 { -sample } else { sample }
}

pub struct Packet<'a> {
    pub pt: u8,
    pub marker: bool,
    pub ts: u32,
    pub payload: &'a [u8],
}

impl<'a> Packet<'a> {
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        if data.len() < 12 || data[0] >> 6 != 2 {
            return None;
        }
        let mut offset = 12 + usize::from(data[0] & 0x0f) * 4;
        if data[0] & 0x10 != 0 {
            let extension = u16::from_be_bytes(data.get(offset + 2..offset + 4)?.try_into().ok()?);
            offset += 4 + 4 * usize::from(extension);
        }
        let mut end = data.len();
        if data[0] & 0x20 != 0 {
            let padding = usize::from(*data.last()?);
            if padding == 0 {
                return None;
            }
            end = end.checked_sub(padding)?;
        }
        Some(Self {
            pt: data[1] & 127,
            marker: data[1] & 128 != 0,
            ts: u32::from_be_bytes(data[4..8].try_into().ok()?),
            payload: data.get(offset..end)?,
        })
    }
}

pub struct Sequencer {
    sequence: u16,
    ssrc: u32,
}

impl Sequencer {
    pub fn new() -> Self {
        let bytes = Uuid::new_v4().into_bytes();
        Self {
            sequence: u16::from_be_bytes([bytes[0], bytes[1]]),
            ssrc: u32::from_be_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]),
        }
    }

    pub fn packet(&mut self, pt: u8, marker: bool, timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(12 + payload.len());
        bytes.extend_from_slice(&[0x80, (pt & 127) | if marker { 0x80 } else { 0 }]);
        bytes.extend_from_slice(&self.sequence.to_be_bytes());
        bytes.extend_from_slice(&timestamp.to_be_bytes());
        bytes.extend_from_slice(&self.ssrc.to_be_bytes());
        bytes.extend_from_slice(payload);
        self.sequence = self.sequence.wrapping_add(1);
        bytes
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Peers {
    local: Option<Description>,
    upstream: Option<Description>,
}

pub struct Relay {
    pub local: SocketAddr,
    pub upstream: SocketAddr,
    peers: watch::Sender<Peers>,
    stats: Arc<Stats>,
    task: JoinHandle<()>,
}

impl Relay {
    pub async fn bind(local: IpAddr, upstream: IpAddr, port: u16) -> Result<Self> {
        let upstream_socket = UdpSocket::bind((upstream, port))
            .await
            .context("binding upstream RTP")?;
        let local_socket = UdpSocket::bind((local, 0))
            .await
            .context("binding local RTP")?;
        let (peers, rx) = watch::channel(Peers::default());
        let stats = Arc::new(Stats::default());
        Ok(Self {
            local: local_socket.local_addr()?,
            upstream: upstream_socket.local_addr()?,
            peers,
            task: tokio::spawn(relay(local_socket, upstream_socket, rx, stats.clone())),
            stats,
        })
    }

    pub fn set(&self, side: Side, description: Description) -> Result<()> {
        let addr = if side == Side::Upstream {
            self.upstream
        } else {
            self.local
        };
        anyhow::ensure!(
            description.remote.is_ipv6() == addr.is_ipv6(),
            "RTP address family differs from its SIP leg"
        );
        self.peers.send_if_modified(|peers| {
            let field = if side == Side::Upstream {
                &mut peers.upstream
            } else {
                &mut peers.local
            };
            let changed = *field != Some(description);
            *field = Some(description);
            changed
        });
        Ok(())
    }

    pub async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
        if let Some(summary) = self.stats.summary() {
            eprintln!("{summary}");
        }
    }

    pub fn clear(&self, side: Side) {
        self.peers.send_modify(|peers| {
            if side == Side::Upstream {
                peers.upstream = None;
            } else {
                peers.local = None;
            }
        });
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn received(
    data: &[u8],
    peer: SocketAddr,
    source: Description,
    destination: Description,
) -> Option<Packet<'_>> {
    (source.remote == peer && source.can_send() && destination.can_receive())
        .then(|| Packet::parse(data))
        .flatten()
}

/// G.711 to G.711 needs no decoding: the payload is forwarded or mapped byte by byte with
/// its own timestamps. Everything else goes through a `Pipe`.
fn byte_mapped(from: Codec, to: Codec) -> bool {
    matches!(
        (from, to),
        (Codec::Pcmu | Codec::Pcma, Codec::Pcmu | Codec::Pcma)
    )
}

fn map_bytes(from: Codec, to: Codec, payload: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    match (from, to) {
        (Codec::Pcmu, Codec::Pcma) => payload
            .iter()
            .map(|&sample| pcm_to_alaw(ulaw_to_pcm(sample)))
            .collect(),
        (Codec::Pcma, Codec::Pcmu) => payload
            .iter()
            .map(|&sample| pcm_to_ulaw(alaw_to_pcm(sample)))
            .collect(),
        _ => std::borrow::Cow::Borrowed(payload),
    }
}

/// The pipe for `from` → `to`, rebuilt when either codec changes mid-call.
fn pipe(slot: &mut Option<Pipe>, from: Codec, to: Codec) -> Option<&mut Pipe> {
    if slot
        .as_ref()
        .is_none_or(|pipe| pipe.from != from || pipe.to != to)
    {
        *slot = Pipe::new(from, to).ok();
    }
    slot.as_mut()
}

async fn relay(
    local: UdpSocket,
    upstream: UdpSocket,
    mut updates: watch::Receiver<Peers>,
    stats: Arc<Stats>,
) {
    let mut local_bytes = [0; 4096];
    let mut upstream_bytes = [0; 4096];
    let mut to_local = Sequencer::new();
    let mut to_upstream = Sequencer::new();
    let mut up_pipe: Option<Pipe> = None;
    let mut down_pipe: Option<Pipe> = None;
    // The far end's last AMR codec mode request (CMR), applied to what we send it.
    let mut request = None;
    let mut peers = Peers::default();
    loop {
        let (from, size, peer) = tokio::select! {
            result = updates.changed() => {
                if result.is_err() { break; }
                peers = *updates.borrow_and_update();
                up_pipe = None;
                down_pipe = None;
                continue;
            }
            result = local.recv_from(&mut local_bytes) => match result {
                Ok((size, peer)) => (Side::Local, size, peer),
                Err(_) => break,
            },
            result = upstream.recv_from(&mut upstream_bytes) => match result {
                Ok((size, peer)) => (Side::Upstream, size, peer),
                Err(_) => break,
            },
        };
        let (Some(local_peer), Some(upstream_peer)) = (peers.local, peers.upstream) else {
            continue;
        };
        if from == Side::Local {
            let Some(packet) = received(&local_bytes[..size], peer, local_peer, upstream_peer)
            else {
                continue;
            };
            if Some(packet.pt) == local_peer.events
                && let Some(pt) = upstream_peer.events
            {
                let _ = upstream
                    .send_to(
                        &to_upstream.packet(pt, packet.marker, packet.ts, packet.payload),
                        upstream_peer.remote,
                    )
                    .await;
                continue;
            }
            let Some(source) = local_peer.received_codec(packet.pt) else {
                continue;
            };
            if packet.payload.is_empty() {
                continue;
            }
            stats.local_in.fetch_add(1, Ordering::Relaxed);
            let target = upstream_peer.audio;
            stats.note(format!(
                "IMS {} with phone {}",
                describe(target.codec),
                describe(source)
            ));
            let packets = if byte_mapped(source, target.codec) {
                vec![(
                    packet.marker,
                    packet.ts,
                    map_bytes(source, target.codec, packet.payload).into_owned(),
                )]
            } else {
                match pipe(&mut up_pipe, source, target.codec)
                    .and_then(|pipe| pipe.push(&packet, request))
                {
                    Some(output) => output.packets,
                    None => continue,
                }
            };
            for (marker, ts, payload) in packets {
                let datagram = to_upstream.packet(target.pt, marker, ts, &payload);
                let _ = upstream.send_to(&datagram, upstream_peer.remote).await;
                stats.upstream_out.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            let Some(packet) = received(&upstream_bytes[..size], peer, upstream_peer, local_peer)
            else {
                continue;
            };
            if Some(packet.pt) == upstream_peer.events
                && let Some(pt) = local_peer.events
            {
                let _ = local
                    .send_to(
                        &to_local.packet(pt, packet.marker, packet.ts, packet.payload),
                        local_peer.remote,
                    )
                    .await;
                continue;
            }
            let Some(source) = upstream_peer.received_codec(packet.pt) else {
                continue;
            };
            if packet.payload.is_empty() {
                continue;
            }
            stats.upstream_in.fetch_add(1, Ordering::Relaxed);
            let target = local_peer.audio;
            let packets = if byte_mapped(source, target.codec) {
                vec![(
                    packet.marker,
                    packet.ts,
                    map_bytes(source, target.codec, packet.payload).into_owned(),
                )]
            } else {
                match pipe(&mut down_pipe, source, target.codec)
                    .and_then(|pipe| pipe.push(&packet, None))
                {
                    Some(output) => {
                        if output.request.is_some() {
                            request = output.request;
                        }
                        output.packets
                    }
                    None => {
                        stats.upstream_undecodable.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
            };
            for (marker, ts, payload) in packets {
                let datagram = to_local.packet(target.pt, marker, ts, &payload);
                let _ = local.send_to(&datagram, local_peer.remote).await;
                stats.local_out.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, hz: &[f64], samples: usize, amplitude: f64) -> Vec<i16> {
        (0..samples)
            .map(|n| {
                let t = n as f64 / f64::from(rate);
                let value: f64 = hz
                    .iter()
                    .map(|f| (std::f64::consts::TAU * f * t).sin())
                    .sum();
                (amplitude * value / hz.len() as f64) as i16
            })
            .collect()
    }

    /// Amplitude of the `hz` component (Goertzel), for a signal sampled at `rate`.
    fn level(signal: &[i16], rate: u32, hz: f64) -> f64 {
        let w = std::f64::consts::TAU * hz / f64::from(rate);
        let (mut s1, mut s2) = (0.0, 0.0);
        for &x in signal {
            let s = f64::from(x) + 2.0 * w.cos() * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        let power = s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2;
        2.0 * power.sqrt() / signal.len() as f64
    }

    fn packet(pt: u8, ts: u32, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x80, pt, 0, 1];
        bytes.extend_from_slice(&ts.to_be_bytes());
        bytes.extend_from_slice(&[0, 0, 0, 1]);
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn nb_codec_handles_octet_aligned_frames_and_rejects_truncation() -> Result<()> {
        assert_eq!(pcm_to_ulaw(0), 0xff);
        assert_eq!(ulaw_to_pcm(0xff), 0);
        assert_eq!(ulaw_to_pcm(0x00), -32124);
        let mut encoder = AmrEncoder::new(Variant::Nb)?;
        let mut decoder = AmrDecoder::new(Variant::Nb)?;
        let source: Vec<i16> = (0..FRAME)
            .map(|sample| if sample % 40 < 20 { 4000 } else { -4000 })
            .collect();
        let encoded = encoder.encode(&source, 7);
        assert_eq!(encoded.len(), 33);
        assert_eq!(&encoded[..2], &[0xf0, 0x3c]);
        assert_eq!(decoder.decode(&encoded).unwrap().pcm.len(), FRAME);
        assert!(decoder.decode(&encoded[..32]).is_none());
        let mut combined = vec![0xf0, 0xbc, 0x7c];
        combined.extend_from_slice(&encoded[2..]);
        assert_eq!(decoder.decode(&combined).unwrap().pcm.len(), 2 * FRAME);
        Ok(())
    }

    #[test]
    fn wb_payloads_follow_rfc_4867_octet_aligned_sizes() -> Result<()> {
        let mut encoder = AmrEncoder::new(Variant::Wb)?;
        let speech = tone(16_000, &[700.0, 5_000.0], 2 * FRAME, 8000.0);
        for (mode, bytes) in WB_BYTES[..9].iter().enumerate() {
            let encoded = encoder.encode(&speech, mode as u8);
            // CMR, ToC (F=0, FT=mode, Q=1), speech bytes.
            assert_eq!(encoded.len(), 2 + bytes, "mode {mode}");
            assert_eq!(encoded[0], 0xf0);
            assert_eq!(encoded[1], (mode as u8) << 3 | 0x04, "mode {mode}");
        }
        Ok(())
    }

    #[test]
    fn wb_round_trip_keeps_wideband_content() -> Result<()> {
        let mut encoder = AmrEncoder::new(Variant::Wb)?;
        let mut decoder = AmrDecoder::new(Variant::Wb)?;
        let input = tone(16_000, &[700.0, 5_000.0], 50 * 2 * FRAME, 12000.0);
        let mut output = Vec::new();
        for frame in input.chunks_exact(2 * FRAME) {
            let decoded = decoder.decode(&encoder.encode(frame, 8)).unwrap();
            assert_eq!(decoded.pcm.len(), 2 * FRAME);
            assert_eq!(decoded.request, None);
            output.extend(decoded.pcm);
        }
        let tail = &output[output.len() / 2..];
        let reference = &input[input.len() / 2..];
        let ratio = level(tail, 16_000, 5_000.0) / level(reference, 16_000, 5_000.0);
        assert!(ratio > 0.3, "5 kHz kept at {ratio:.2}");
        let ratio = level(tail, 16_000, 700.0) / level(reference, 16_000, 700.0);
        assert!(ratio > 0.5, "700 Hz kept at {ratio:.2}");
        Ok(())
    }

    #[test]
    fn decoder_reports_the_codec_mode_request() -> Result<()> {
        let mut encoder = AmrEncoder::new(Variant::Wb)?;
        let mut decoder = AmrDecoder::new(Variant::Wb)?;
        let mut encoded = encoder.encode(&vec![0; 2 * FRAME], 2);
        encoded[0] = 0x10; // CMR = mode 1
        assert_eq!(decoder.decode(&encoded).unwrap().request, Some(1));
        Ok(())
    }

    #[test]
    fn modes_follow_mode_set_and_requests() {
        assert_eq!(Variant::Wb.mode(ALL_MODES, None), 8);
        assert_eq!(Variant::Nb.mode(ALL_MODES, None), 7);
        assert_eq!(Variant::Wb.mode(0b1111, None), 3);
        assert_eq!(Variant::Wb.mode(0b1111, Some(1)), 1);
        assert_eq!(Variant::Wb.mode(0b1111, Some(5)), 3);
        assert_eq!(Variant::Nb.mode(1 << 2, Some(7)), 2);
    }

    #[test]
    fn resampler_keeps_speech_band_and_removes_aliases() {
        let input = tone(8_000, &[1_000.0], 8_000, 10000.0);
        let up = Resampler::new(8_000, 16_000).unwrap().process(&input);
        assert_eq!(up.len(), 2 * input.len());
        let gain = level(&up[1000..], 16_000, 1_000.0) / level(&input[500..], 8_000, 1_000.0);
        assert!(
            (0.89..1.12).contains(&gain),
            "upsampled 1 kHz gain {gain:.3}"
        );
        let image = level(&up[1000..], 16_000, 7_000.0) / level(&up[1000..], 16_000, 1_000.0);
        assert!(image < 0.01, "7 kHz image at {image:.4}");

        let wide = tone(16_000, &[1_000.0], 16_000, 10000.0);
        let down = Resampler::new(16_000, 8_000).unwrap().process(&wide);
        assert_eq!(down.len(), wide.len() / 2);
        let gain = level(&down[500..], 8_000, 1_000.0) / level(&wide[1000..], 16_000, 1_000.0);
        assert!(
            (0.89..1.12).contains(&gain),
            "downsampled 1 kHz gain {gain:.3}"
        );
        // 6 kHz cannot exist at 8 kHz; unfiltered it would alias to 2 kHz.
        let high = tone(16_000, &[6_000.0], 16_000, 10000.0);
        let down = Resampler::new(16_000, 8_000).unwrap().process(&high);
        let alias = level(&down[500..], 8_000, 2_000.0) / 10000.0;
        assert!(alias < 0.01, "6 kHz aliased at {alias:.4}");
    }

    #[test]
    fn wb_to_pcmu_keeps_a_continuous_timeline() -> Result<()> {
        let wb = Codec::AmrWb { modes: ALL_MODES };
        let mut encoder = AmrEncoder::new(Variant::Wb)?;
        let mut pipe = Pipe::new(wb, Codec::Pcmu)?;
        let frame = encoder.encode(&tone(16_000, &[700.0], 2 * FRAME, 8000.0), 2);
        let mut sent = Vec::new();
        for ts in [1000u32, 1320, 1640, 2920] {
            let bytes = packet(96, ts, &frame);
            let output = pipe.push(&Packet::parse(&bytes).unwrap(), None).unwrap();
            sent.extend(
                output
                    .packets
                    .into_iter()
                    .map(|(marker, ts, payload)| (marker, ts, payload.len())),
            );
        }
        // 16 kHz timestamps become 8 kHz ones; the jump at 2920 starts a new talkspurt.
        assert_eq!(
            sent,
            [
                (true, 1000, 160),
                (false, 1160, 160),
                (false, 1320, 160),
                (true, 1960, 160)
            ]
        );
        Ok(())
    }

    #[test]
    fn pcmu_to_wb_packs_20_ms_frames_at_16_khz() -> Result<()> {
        let wb = Codec::AmrWb { modes: 0b1111 };
        let mut pipe = Pipe::new(Codec::Pcmu, wb)?;
        let audio: Vec<u8> = tone(8_000, &[500.0], 4 * FRAME, 8000.0)
            .into_iter()
            .map(pcm_to_ulaw)
            .collect();
        let mut sent = Vec::new();
        // 10 ms packets: two make one AMR-WB frame.
        for (index, chunk) in audio.chunks(80).enumerate() {
            let bytes = packet(0, 4000 + 80 * index as u32, chunk);
            let output = pipe.push(&Packet::parse(&bytes).unwrap(), None).unwrap();
            sent.extend(
                output
                    .packets
                    .into_iter()
                    .map(|(marker, ts, payload)| (marker, ts, payload[1])),
            );
        }
        // mode-set 0..3 allows at most mode 3 (14.25 kbit/s): ToC 0x1c.
        assert_eq!(
            sent,
            [
                (true, 4000, 0x1c),
                (false, 4320, 0x1c),
                (false, 4640, 0x1c),
                (false, 4960, 0x1c)
            ]
        );
        Ok(())
    }

    #[test]
    fn nb_to_l16_has_no_energy_above_4_khz() -> Result<()> {
        let nb = Codec::Amr { modes: ALL_MODES };
        let mut encoder = AmrEncoder::new(Variant::Nb)?;
        let mut pipe = Pipe::new(nb, Codec::L16)?;
        let speech = tone(8_000, &[300.0, 1_100.0, 2_900.0], 100 * FRAME, 12000.0);
        let mut wide = Vec::new();
        for (index, chunk) in speech.chunks_exact(FRAME).enumerate() {
            let bytes = packet(118, 160 * index as u32, &encoder.encode(chunk, 7));
            for (_, _, payload) in pipe
                .push(&Packet::parse(&bytes).unwrap(), None)
                .unwrap()
                .packets
            {
                wide.extend(
                    payload
                        .chunks_exact(2)
                        .map(|pair| i16::from_be_bytes([pair[0], pair[1]])),
                );
            }
        }
        let tail = &wide[wide.len() / 2..];
        let band = level(tail, 16_000, 1_100.0);
        for image in [5_100.0, 6_900.0, 7_700.0] {
            let ratio = level(tail, 16_000, image) / band;
            assert!(ratio < 0.01, "{image} Hz image at {ratio:.4}");
        }
        Ok(())
    }

    fn evs(hf_only: bool) -> Codec {
        Codec::Evs {
            br: (59, 244),
            bw: (0, 2),
            hf_only,
        }
    }

    #[test]
    fn evs_round_trip_keeps_wideband_content() -> Result<()> {
        let mut encoder = EvsEncoder::new(24_400, evs::Band::Wide, false, 16_000)?;
        let mut decoder = EvsDecoder::new(false, 16_000)?;
        let input = tone(16_000, &[700.0, 5_000.0], 50 * 2 * FRAME, 12000.0);
        let mut output = Vec::new();
        for frame in input.chunks_exact(2 * FRAME) {
            let payload = encoder.encode(frame);
            // Compact format: 24.4 kbit/s is 488 bits, with no header.
            assert_eq!(payload.len(), 61);
            let pcm = decoder.decode(&payload).unwrap();
            assert_eq!(pcm.len(), 2 * FRAME);
            output.extend(pcm);
        }
        let tail = &output[output.len() / 2..];
        let reference = &input[input.len() / 2..];
        for hz in [700.0, 5_000.0] {
            let ratio = level(tail, 16_000, hz) / level(reference, 16_000, hz);
            assert!(ratio > 0.5, "{hz} Hz kept at {ratio:.2}");
        }
        Ok(())
    }

    #[test]
    fn evs_header_full_payloads_carry_a_toc_byte() -> Result<()> {
        let mut encoder = EvsEncoder::new(13_200, evs::Band::Wide, true, 16_000)?;
        let speech = tone(16_000, &[700.0], 2 * FRAME, 8000.0);
        let payload = encoder.encode(&speech);
        // ToC: EVS primary, frame type 4 (13.2 kbit/s), then 264 bits.
        assert_eq!(payload.len(), 34);
        assert_eq!(payload[0], 0x04);
        for header_full in [true, false] {
            let mut decoder = EvsDecoder::new(header_full, 16_000)?;
            assert_eq!(decoder.decode(&payload).unwrap().len(), 2 * FRAME);
        }
        // A NO_DATA frame decodes to nothing; garbage does not decode.
        assert_eq!(
            EvsDecoder::new(true, 16_000)?
                .decode(&[0x0f])
                .unwrap()
                .len(),
            0
        );
        assert!(EvsDecoder::new(false, 16_000)?.decode(&[0x77; 3]).is_none());
        Ok(())
    }

    #[test]
    fn l16_to_evs_sends_20_ms_compact_frames() -> Result<()> {
        let mut pipe = Pipe::new(Codec::L16, evs(false))?;
        let audio: Vec<u8> = tone(16_000, &[500.0], 2 * FRAME, 8000.0)
            .into_iter()
            .flat_map(i16::to_be_bytes)
            .collect();
        let mut sent = Vec::new();
        for ts in [0u32, 320] {
            let bytes = packet(97, ts, &audio);
            let output = pipe.push(&Packet::parse(&bytes).unwrap(), None).unwrap();
            sent.extend(
                output
                    .packets
                    .into_iter()
                    .map(|(marker, ts, payload)| (marker, ts, payload.len())),
            );
        }
        assert_eq!(sent, [(true, 0, 61), (false, 320, 61)]);
        Ok(())
    }

    #[test]
    fn evs_to_pcmu_rescales_timestamps() -> Result<()> {
        let mut encoder = EvsEncoder::new(24_400, evs::Band::Wide, false, 16_000)?;
        let mut pipe = Pipe::new(evs(false), Codec::Pcmu)?;
        let frame = encoder.encode(&tone(16_000, &[700.0], 2 * FRAME, 8000.0));
        let mut sent = Vec::new();
        for ts in [3200u32, 3520] {
            let bytes = packet(110, ts, &frame);
            let output = pipe.push(&Packet::parse(&bytes).unwrap(), None).unwrap();
            sent.extend(
                output
                    .packets
                    .into_iter()
                    .map(|(marker, ts, payload)| (marker, ts, payload.len())),
            );
        }
        assert_eq!(sent, [(true, 3200, 160), (false, 3360, 160)]);
        Ok(())
    }

    /// Share of `signal`'s energy above `hz` (sampled at 48 kHz), by a windowed-sinc high-pass.
    fn energy_above(signal: &[i16], hz: f64) -> f64 {
        const TAPS: usize = 255;
        let cutoff = hz / 48_000.0;
        let middle = (TAPS - 1) as f64 / 2.0;
        let taps: Vec<f64> = (0..TAPS)
            .map(|n| {
                let x = n as f64 - middle;
                let low = if x == 0.0 {
                    2.0 * cutoff
                } else {
                    (std::f64::consts::TAU * cutoff * x).sin() / (std::f64::consts::PI * x)
                };
                let window =
                    0.54 - 0.46 * (std::f64::consts::TAU * n as f64 / (TAPS - 1) as f64).cos();
                (if x == 0.0 { 1.0 } else { 0.0 }) - low * window
            })
            .collect();
        let samples: Vec<f64> = signal.iter().map(|&x| f64::from(x)).collect();
        let total: f64 = samples.iter().map(|x| x * x).sum();
        let high: f64 = samples
            .windows(TAPS)
            .map(|window| {
                window
                    .iter()
                    .zip(&taps)
                    .map(|(x, h)| x * h)
                    .sum::<f64>()
                    .powi(2)
            })
            .sum();
        high / total
    }

    #[test]
    fn evs_and_opus_carry_super_wideband_both_ways() -> Result<()> {
        // 48 kHz audio with content at 700 Hz, 3 kHz, 9 kHz and 12 kHz.
        let input = tone(
            48_000,
            &[700.0, 3_000.0, 9_000.0, 12_000.0],
            100 * 960,
            12000.0,
        );
        let reference = energy_above(&input[input.len() / 2..], 8_000.0);

        // Opus from the phone to EVS for IMS: 960-tick Opus timestamps become 320-tick EVS ones.
        let mut phone = OpusEncoder::new(48_000)?;
        let mut up = Pipe::new(Codec::Opus, evs(false))?;
        let mut ims = EvsDecoder::new(false, 48_000)?;
        let mut heard = Vec::new();
        let mut stamps = Vec::new();
        for (index, chunk) in input.chunks_exact(960).enumerate() {
            let bytes = packet(123, 960 * index as u32, &phone.encode(chunk));
            for (_, ts, payload) in up
                .push(&Packet::parse(&bytes).unwrap(), None)
                .unwrap()
                .packets
            {
                assert_eq!(payload.len(), 61);
                stamps.push(ts);
                heard.extend(ims.decode(&payload).unwrap());
            }
        }
        assert_eq!(&stamps[..3], &[0, 320, 640]);
        let ratio = energy_above(&heard[heard.len() / 2..], 8_000.0) / reference;
        assert!(
            ratio > 0.3,
            "IMS hears {ratio:.2} of the energy above 8 kHz"
        );

        // EVS from IMS to Opus for the phone.
        let mut far = EvsEncoder::new(24_400, evs::Band::SuperWide, false, 48_000)?;
        let mut down = Pipe::new(evs(false), Codec::Opus)?;
        let mut handset = OpusDecoder::new(48_000)?;
        let mut heard = Vec::new();
        let mut stamps = Vec::new();
        for (index, chunk) in input.chunks_exact(960).enumerate() {
            let bytes = packet(110, 5_000 + 320 * index as u32, &far.encode(chunk));
            for (_, ts, payload) in down
                .push(&Packet::parse(&bytes).unwrap(), None)
                .unwrap()
                .packets
            {
                stamps.push(ts);
                heard.extend(handset.decode(&payload).unwrap());
            }
        }
        assert_eq!(&stamps[..3], &[5_000, 5_960, 6_920]);
        let ratio = energy_above(&heard[heard.len() / 2..], 8_000.0) / reference;
        assert!(
            ratio > 0.3,
            "the phone hears {ratio:.2} of the energy above 8 kHz"
        );
        Ok(())
    }

    #[test]
    fn opus_meets_narrowband_and_wideband_at_their_own_rates() -> Result<()> {
        // PCMU from IMS: Opus runs at 8 kHz, and timestamps scale by six.
        let mut down = Pipe::new(Codec::Pcmu, Codec::Opus)?;
        let mut sent = Vec::new();
        for ts in [800u32, 960] {
            let bytes = packet(0, ts, &[0xff; FRAME]);
            for (marker, ts, payload) in down
                .push(&Packet::parse(&bytes).unwrap(), None)
                .unwrap()
                .packets
            {
                assert!(!payload.is_empty());
                sent.push((marker, ts));
            }
        }
        assert_eq!(sent, [(true, 800), (false, 1_760)]);
        // Opus to AMR-WB: Opus runs at 16 kHz, and timestamps scale by a third.
        let wb = Codec::AmrWb { modes: ALL_MODES };
        let mut phone = OpusEncoder::new(16_000)?;
        let mut up = Pipe::new(Codec::Opus, wb)?;
        let mut sent = Vec::new();
        for ts in [9_600u32, 10_560] {
            let bytes = packet(
                123,
                ts,
                &phone.encode(&tone(16_000, &[500.0], 2 * FRAME, 8000.0)),
            );
            for (marker, ts, payload) in up
                .push(&Packet::parse(&bytes).unwrap(), None)
                .unwrap()
                .packets
            {
                sent.push((marker, ts, payload.len()));
            }
        }
        assert_eq!(sent, [(true, 9_600, 62), (false, 9_920, 62)]);
        Ok(())
    }

    #[test]
    fn l16_to_nb_downsamples_and_rescales_timestamps() -> Result<()> {
        let nb = Codec::Amr { modes: ALL_MODES };
        let mut pipe = Pipe::new(Codec::L16, nb)?;
        let audio: Vec<u8> = tone(16_000, &[500.0], 2 * FRAME, 8000.0)
            .into_iter()
            .flat_map(i16::to_be_bytes)
            .collect();
        let mut sent = Vec::new();
        for ts in [0u32, 320] {
            let bytes = packet(97, ts, &audio);
            let output = pipe.push(&Packet::parse(&bytes).unwrap(), None).unwrap();
            sent.extend(
                output
                    .packets
                    .into_iter()
                    .map(|(marker, ts, payload)| (marker, ts, payload.len())),
            );
        }
        assert_eq!(sent, [(true, 0, 33), (false, 160, 33)]);
        Ok(())
    }
}
