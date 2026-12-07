use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};

const AMR_PT: u8 = 118;
const AMR_WB_PT: u8 = 96;
const EVS_PT: u8 = 110;
/// The Grandstream default for Opus (and outside the other numbers used here).
const OPUS_PT: u8 = 123;
pub const L16_PT: u8 = 97;
/// No `mode-set` restriction: every mode of the codec is allowed.
pub const ALL_MODES: u16 = u16::MAX;

static WIDEBAND: AtomicBool = AtomicBool::new(true);
static EVS: AtomicBool = AtomicBool::new(true);
static OPUS: AtomicBool = AtomicBool::new(true);

/// Which codecs beyond AMR-NB and G.711 are offered and accepted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Prefs {
    /// AMR-WB on the IMS leg (`AMR_WB`, on by default).
    pub amr_wb: bool,
    /// EVS on the IMS leg (`EVS`, on by default).
    pub evs: bool,
    /// Opus on the phone leg (`OPUS`, on by default).
    pub opus: bool,
}

impl Prefs {
    pub fn set(self) {
        WIDEBAND.store(self.amr_wb, Ordering::Relaxed);
        EVS.store(self.evs, Ordering::Relaxed);
        OPUS.store(self.opus, Ordering::Relaxed);
    }

    fn current() -> Self {
        Self {
            amr_wb: WIDEBAND.load(Ordering::Relaxed),
            evs: EVS.load(Ordering::Relaxed),
            opus: OPUS.load(Ordering::Relaxed),
        }
    }
}

/// EVS bit rates in units of 100 bit/s: 5.9 (source-controlled VBR), then the primary rates.
const EVS_RATES: [u16; 12] = [59, 72, 80, 96, 132, 164, 244, 320, 480, 640, 960, 1280];
/// Highest EVS rate this proxy sends: 24.4 kbit/s carries super-wideband speech well.
const EVS_MAX_SEND: u16 = 244;
const EVS_BANDS: [&str; 4] = ["nb", "wb", "swb", "fb"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Codec {
    Pcmu,
    Pcma,
    /// AMR-NB, octet-aligned. Bit `n` of `modes` allows mode `n` (0..=7).
    Amr {
        modes: u16,
    },
    /// AMR-WB, octet-aligned. Bit `n` of `modes` allows mode `n` (0..=8).
    AmrWb {
        modes: u16,
    },
    /// 16-bit linear PCM at 16 kHz. Local leg only (the diagnostic call records with it).
    L16,
    /// Opus, mono, at the 48 kHz RTP clock of RFC 7587. Local leg only.
    Opus,
    /// EVS (3GPP TS 26.445 payload format). `br` is the allowed bit-rate range in units of
    /// 100 bit/s and `bw` the allowed bandwidth range (0 nb, 1 wb, 2 swb, 3 fb), both for
    /// what the far end receives; `hf_only` means header-full payloads only.
    Evs {
        br: (u16, u16),
        bw: (u8, u8),
        hf_only: bool,
    },
}

impl Codec {
    /// RTP clock rate. For all but Opus it is also the audio sample rate.
    pub fn clock(self) -> u32 {
        match self {
            Self::Opus => 48_000,
            Self::AmrWb { .. } | Self::L16 | Self::Evs { .. } => 16_000,
            Self::Pcmu | Self::Pcma | Self::Amr { .. } => 8_000,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Pcmu => "PCMU",
            Self::Pcma => "PCMA",
            Self::Amr { .. } => "AMR",
            Self::AmrWb { .. } => "AMR-WB",
            Self::L16 => "L16",
            Self::Evs { .. } => "EVS",
            Self::Opus => "opus",
        }
    }

    /// What this proxy offers for EVS: 5.9 to 24.4 kbit/s, narrowband to super-wideband.
    const EVS_OFFER: Self = Self::Evs {
        br: (59, EVS_MAX_SEND),
        bw: (0, 2),
        hf_only: false,
    };

    /// The EVS bit rate to send, in bit/s: the highest primary rate the far end accepts,
    /// up to 24.4 kbit/s. `None` when it only accepts 5.9 kbit/s VBR, which is not sent.
    pub fn evs_rate(self) -> Option<u32> {
        let Self::Evs {
            br: (low, high), ..
        } = self
        else {
            return None;
        };
        EVS_RATES[1..]
            .iter()
            .copied()
            .filter(|&rate| rate >= low && rate <= high.min(EVS_MAX_SEND))
            .max()
            .map(|rate| u32::from(rate) * 100)
    }

    /// The widest EVS bandwidth to send (0 nb, 1 wb, 2 swb), as offered. Super-wideband
    /// needs 48 kHz audio, which the proxy has only when the phone uses Opus.
    pub fn evs_band(self) -> u8 {
        match self {
            Self::Evs { bw: (_, high), .. } => high.min(2),
            _ => 0,
        }
    }

    /// Payload number this proxy uses when it offers the codec.
    fn offered_pt(self) -> Option<u8> {
        match self {
            Self::Pcmu => Some(0),
            Self::Amr { .. } => Some(AMR_PT),
            Self::AmrWb { .. } => Some(AMR_WB_PT),
            Self::Evs { .. } => Some(EVS_PT),
            Self::Opus => Some(OPUS_PT),
            Self::Pcma | Self::L16 => None,
        }
    }

    fn kind(self) -> u8 {
        match self {
            Self::Pcmu => 0,
            Self::Pcma => 1,
            Self::Amr { .. } => 2,
            Self::AmrWb { .. } => 3,
            Self::L16 => 4,
            Self::Evs { .. } => 5,
            Self::Opus => 6,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Audio {
    pub pt: u8,
    pub codec: Codec,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Local,
    Upstream,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Direction {
    Both,
    Send,
    Receive,
    Inactive,
}

impl Direction {
    fn parse(line: &str) -> Option<Self> {
        Some(match line {
            "a=sendrecv" => Self::Both,
            "a=sendonly" => Self::Send,
            "a=recvonly" => Self::Receive,
            "a=inactive" => Self::Inactive,
            _ => return None,
        })
    }

    fn reverse(self) -> &'static str {
        match self {
            Self::Both => "sendrecv",
            Self::Send => "recvonly",
            Self::Receive => "sendonly",
            Self::Inactive => "inactive",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Description {
    pub remote: SocketAddr,
    pub audio: Audio,
    pub events: Option<u8>,
    direction: Direction,
    alternates: [Option<Audio>; 3],
    answer_to_offer: bool,
}

impl Description {
    pub fn can_send(self) -> bool {
        matches!(self.direction, Direction::Send | Direction::Both)
    }

    pub fn can_receive(self) -> bool {
        matches!(self.direction, Direction::Receive | Direction::Both)
    }

    pub fn received_codec(self, pt: u8) -> Option<Codec> {
        let codecs = || std::iter::once(self.audio).chain(self.alternates.into_iter().flatten());
        let audio = codecs().find(|audio| audio.pt == pt);
        audio.map(|audio| audio.codec).or_else(|| {
            // An answer can assign a different payload number for the same codec.
            codecs().find_map(|audio| {
                (self.answer_to_offer && audio.codec.offered_pt() == Some(pt))
                    .then_some(audio.codec)
            })
        })
    }

    pub fn parse(body: &[u8], side: Side, answer_to_offer: bool) -> Result<Self> {
        Self::parse_with(body, side, answer_to_offer, Prefs::current())
    }

    fn parse_with(body: &[u8], side: Side, answer_to_offer: bool, prefs: Prefs) -> Result<Self> {
        let sdp = std::str::from_utf8(body).context("invalid SDP text")?;
        ensure!(
            sdp.lines().next().is_some_and(|line| line.trim() == "v=0"),
            "missing SDP version"
        );
        let mut session_ip = None;
        let mut audio_ip = None;
        let mut session_direction = Direction::Both;
        let mut audio_direction = None;
        let mut audio = None;
        let mut rtpmap = HashMap::new();
        let mut fmtp = HashMap::new();
        let mut session = true;
        let mut in_audio = false;
        for line in sdp.lines().map(str::trim) {
            if let Some(media) = line.strip_prefix("m=") {
                if in_audio {
                    break;
                }
                session = false;
                if let Some(fields) = media.strip_prefix("audio ") {
                    let mut fields = fields.split_ascii_whitespace();
                    let port: u16 = fields.next().context("missing SDP audio port")?.parse()?;
                    ensure!(
                        port > 0 && fields.next() == Some("RTP/AVP"),
                        "unsupported SDP audio transport"
                    );
                    audio = Some((
                        port,
                        fields
                            .filter_map(|pt| pt.parse::<u8>().ok().filter(|pt| *pt < 128))
                            .collect::<Vec<_>>(),
                    ));
                    in_audio = true;
                }
            } else if let Some(connection) = line.strip_prefix("c=IN ") {
                let (family, ip) = connection
                    .split_once(' ')
                    .context("invalid SDP connection")?;
                if session || in_audio {
                    let ip: IpAddr = ip.trim().parse().context("invalid SDP connection IP")?;
                    ensure!(
                        matches!(
                            (family, ip),
                            ("IP4", IpAddr::V4(_)) | ("IP6", IpAddr::V6(_))
                        ),
                        "SDP address family mismatch"
                    );
                    if session {
                        session_ip = Some(ip);
                    } else {
                        audio_ip = Some(ip);
                    }
                }
            } else if let Some(direction) = Direction::parse(line) {
                if session {
                    session_direction = direction;
                } else if in_audio {
                    audio_direction = Some(direction);
                }
            } else if in_audio {
                for (prefix, values) in [("a=rtpmap:", &mut rtpmap), ("a=fmtp:", &mut fmtp)] {
                    if let Some((pt, value)) = line
                        .strip_prefix(prefix)
                        .and_then(|value| value.split_once(char::is_whitespace))
                        && let Ok(pt) = pt.parse::<u8>()
                    {
                        values.insert(pt, value.trim());
                    }
                }
            }
        }
        let (port, pts) = audio.context("SDP has no audio media")?;
        let ip = audio_ip.or(session_ip).context("SDP has no RTP address")?;
        ensure!(!ip.is_multicast(), "multicast RTP is unsupported");
        let direction = if ip.is_unspecified() {
            Direction::Inactive
        } else {
            audio_direction.unwrap_or(session_direction)
        };
        let remote = SocketAddr::new(ip, port);
        let mapped = |pt, codec| {
            rtpmap
                .get(&pt)
                .is_some_and(|value| mono_mapping(value, codec))
        };
        let events = pts.iter().copied().find(|pt| {
            *pt >= 96 && (!answer_to_offer || *pt == 101) && mapped(*pt, "telephone-event/8000")
        });
        let formats = pts.into_iter().filter_map(|pt| {
            let codec = match pt {
                0 if !rtpmap.contains_key(&pt) || mapped(pt, "PCMU/8000") => Codec::Pcmu,
                8 if side == Side::Upstream
                    && !answer_to_offer
                    && (!rtpmap.contains_key(&pt) || mapped(pt, "PCMA/8000")) =>
                {
                    Codec::Pcma
                }
                96..=127 if mapped(pt, "PCMU/8000") => Codec::Pcmu,
                96..=127 if side == Side::Upstream && mapped(pt, "AMR/8000") => Codec::Amr {
                    modes: amr_modes(fmtp.get(&pt).copied().unwrap_or_default(), 7)?,
                },
                96..=127 if side == Side::Upstream && prefs.evs && mapped(pt, "EVS/16000") => {
                    evs_params(fmtp.get(&pt).copied().unwrap_or_default())?
                }
                96..=127
                    if side == Side::Upstream && prefs.amr_wb && mapped(pt, "AMR-WB/16000") =>
                {
                    Codec::AmrWb {
                        modes: amr_modes(fmtp.get(&pt).copied().unwrap_or_default(), 8)?,
                    }
                }
                96..=127 if side == Side::Local && mapped(pt, "L16/16000") => Codec::L16,
                96..=127
                    if side == Side::Local
                        && prefs.opus
                        && rtpmap.get(&pt).is_some_and(|value| opus_mapping(value)) =>
                {
                    Codec::Opus
                }
                _ => return None,
            };
            Some(Audio { pt, codec })
        });
        let mut formats = formats.collect::<Vec<_>>();
        // The phone leg takes Opus wherever the phone lists it: it is the only phone codec
        // that carries EVS's super-wideband audio.
        if side == Side::Local
            && let Some(index) = formats.iter().position(|audio| audio.codec == Codec::Opus)
        {
            let opus = formats.remove(index);
            formats.insert(0, opus);
        }
        let mut formats = formats.into_iter();
        let audio = formats.next().context(match side {
            Side::Local => "local SDP has no supported audio format (Opus or PCMU)",
            Side::Upstream => "IMS SDP has no supported audio format",
        })?;
        // Our answer to an incoming offer advertises one codec. An answer to our
        // multi-codec IMS offer can keep several and switch between them during the call.
        let mut alternates = [None; 3];
        if side == Side::Upstream && answer_to_offer {
            let mut seen = vec![audio.codec.kind()];
            for (slot, other) in alternates.iter_mut().zip(formats.filter(|other| {
                let new = !seen.contains(&other.codec.kind()) && other.codec != Codec::Pcma;
                if new {
                    seen.push(other.codec.kind());
                }
                new
            })) {
                *slot = Some(other);
            }
        }
        Ok(Self {
            remote,
            audio,
            events,
            direction,
            alternates,
            answer_to_offer,
        })
    }

    pub fn answer(self, addr: SocketAddr) -> String {
        render(addr, &[self.audio], self.events, self.direction.reverse())
    }

    /// Answers a mid-dialog offer (UPDATE). The SDP version must increase within
    /// the session, and RFC 3312 precondition lines in the offer are mirrored with
    /// our side's resources reported as already reserved.
    pub fn answer_update(self, addr: SocketAddr, version: u32, offer: &[u8]) -> String {
        let mut sdp =
            self.answer(addr)
                .replacen("o=JioCall 1 1 ", &format!("o=JioCall 1 {version} "), 1);
        sdp.push_str(&precondition_answer(offer));
        sdp
    }
}

fn precondition_answer(offer: &[u8]) -> String {
    let mut lines = String::new();
    for line in String::from_utf8_lossy(offer).lines().map(str::trim) {
        let mirrored = if let Some(rest) = line.strip_prefix("a=curr:qos ") {
            match rest.split_once(' ') {
                Some(("local", direction)) => format!("a=curr:qos remote {direction}"),
                Some(("remote", _)) => "a=curr:qos local sendrecv".to_owned(),
                _ => line.to_owned(),
            }
        } else if let Some(rest) = line.strip_prefix("a=des:qos ") {
            let mut fields = rest.split_ascii_whitespace();
            match (fields.next(), fields.next(), fields.next()) {
                (Some(strength), Some("local"), Some(direction)) => {
                    format!("a=des:qos {strength} remote {direction}")
                }
                (Some(strength), Some("remote"), Some(direction)) => {
                    format!("a=des:qos {strength} local {direction}")
                }
                _ => line.to_owned(),
            }
        } else {
            continue;
        };
        lines.push_str(&mirrored);
        lines.push_str("\r\n");
    }
    lines
}

/// Opus is always mapped as `opus/48000/2` (RFC 7587), even for mono audio.
fn opus_mapping(mapping: &str) -> bool {
    let mapping = mapping.to_ascii_lowercase();
    mapping == "opus/48000/2" || mapping == "opus/48000"
}

fn mono_mapping(mapping: &str, codec: &str) -> bool {
    if let Some(name) = mapping.strip_suffix("/1") {
        name.eq_ignore_ascii_case(codec)
    } else {
        mapping.eq_ignore_ascii_case(codec)
    }
}

/// Parses an AMR or AMR-WB `fmtp` line into a mode bitmask. Only the octet-aligned,
/// non-interleaved, CRC-free format is supported; `max_mode` is 7 for AMR and 8 for AMR-WB.
fn amr_modes(fmtp: &str, max_mode: u8) -> Option<u16> {
    let mut octets = false;
    let mut modes = ALL_MODES;
    for part in fmtp.split(';') {
        let Some((key, value)) = part.trim().split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "octet-align" => octets = value.trim() == "1",
            "crc" | "robust-sorting" | "interleaving" if value.trim() != "0" => return None,
            "mode-set" => {
                modes = 0;
                for value in value.split(',') {
                    let value = value.trim().parse::<u8>().ok()?;
                    if value > max_mode {
                        return None;
                    }
                    modes |= 1 << value;
                }
            }
            _ => {}
        }
    }
    (octets && modes != 0).then_some(modes)
}

/// Parses EVS `fmtp` parameters (TS 26.445 A.3). Returns `None` for sessions this proxy
/// cannot serve: AMR-WB IO start mode, or only 5.9 kbit/s VBR.
fn evs_params(fmtp: &str) -> Option<Codec> {
    fn rates(value: &str) -> Option<(u16, u16)> {
        let rate = |text: &str| {
            let tenths = (text.trim().parse::<f32>().ok()? * 10.0).round() as u16;
            EVS_RATES.contains(&tenths).then_some(tenths)
        };
        match value.split_once('-') {
            Some((low, high)) => Some((rate(low)?, rate(high)?)).filter(|(low, high)| low <= high),
            None => rate(value).map(|rate| (rate, rate)),
        }
    }
    fn bands(value: &str) -> Option<(u8, u8)> {
        let band = |text: &str| {
            let text = text.trim().to_ascii_lowercase();
            EVS_BANDS
                .iter()
                .position(|name| *name == text)
                .map(|index| index as u8)
        };
        match value.split_once('-') {
            Some((low, high)) => Some((band(low)?, band(high)?)).filter(|(low, high)| low <= high),
            None => band(value).map(|band| (band, band)),
        }
    }
    let (mut br, mut br_recv, mut bw, mut bw_recv, mut hf_only) = (None, None, None, None, false);
    for part in fmtp.split(';') {
        let Some((key, value)) = part.trim().split_once('=') else {
            continue;
        };
        match key.trim().to_ascii_lowercase().as_str() {
            "br" => br = Some(rates(value)?),
            "br-recv" => br_recv = Some(rates(value)?),
            "bw" => bw = Some(bands(value)?),
            "bw-recv" => bw_recv = Some(bands(value)?),
            "hf-only" => hf_only = value.trim() == "1",
            "evs-mode-switch" if value.trim() == "1" => return None,
            _ => {}
        }
    }
    let codec = Codec::Evs {
        br: br_recv
            .or(br)
            .unwrap_or((EVS_RATES[0], EVS_RATES[EVS_RATES.len() - 1])),
        bw: bw_recv.or(bw).unwrap_or((0, 3)),
        hf_only,
    };
    codec.evs_rate().map(|_| codec)
}

pub fn offer(addr: SocketAddr, side: Side) -> String {
    offer_with(addr, side, Prefs::current())
}

fn offer_with(addr: SocketAddr, side: Side, prefs: Prefs) -> String {
    let pcmu = Audio {
        pt: 0,
        codec: Codec::Pcmu,
    };
    let amr = Audio {
        pt: AMR_PT,
        codec: Codec::Amr { modes: ALL_MODES },
    };
    let amr_wb = Audio {
        pt: AMR_WB_PT,
        codec: Codec::AmrWb { modes: ALL_MODES },
    };
    let evs = Audio {
        pt: EVS_PT,
        codec: Codec::EVS_OFFER,
    };
    let opus = Audio {
        pt: OPUS_PT,
        codec: Codec::Opus,
    };
    // Jio picks the first codec it shares with the far end: EVS gives HD+ on a Jio-to-Jio
    // call. It answers AMR-NB whenever the offer lists it, even after AMR-WB, and moves a
    // call that reached AMR-WB back to NB with an UPDATE; offered without NB, a Jio-to-Jio
    // call stays on AMR-WB (HD). NB is still accepted when IMS offers it.
    let mut codecs = Vec::new();
    match side {
        Side::Upstream => {
            if prefs.evs {
                codecs.push(evs);
            }
            if prefs.amr_wb {
                codecs.push(amr_wb);
            } else {
                codecs.push(amr);
            }
            codecs.push(pcmu);
        }
        Side::Local => {
            if prefs.opus {
                codecs.push(opus);
            }
            codecs.push(pcmu);
        }
    }
    let codecs = &codecs[..];
    render(addr, codecs, Some(101), "sendrecv")
}

/// Local SDP for the diagnostic call: 16 kHz linear PCM, so a wideband call is recorded
/// at full bandwidth.
pub fn offer_l16(addr: SocketAddr) -> String {
    render(
        addr,
        &[Audio {
            pt: L16_PT,
            codec: Codec::L16,
        }],
        None,
        "sendrecv",
    )
}

fn render(addr: SocketAddr, codecs: &[Audio], events: Option<u8>, direction: &str) -> String {
    use std::fmt::Write;
    let family = if addr.is_ipv6() { "IP6" } else { "IP4" };
    let ip = addr.ip();
    let mut sdp = format!(
        "v=0\r\no=JioCall 1 1 IN {family} {ip}\r\ns=-\r\nc=IN {family} {ip}\r\nt=0 0\r\nm=audio {} RTP/AVP",
        addr.port()
    );
    for audio in codecs {
        let _ = write!(sdp, " {}", audio.pt);
    }
    if let Some(pt) = events {
        let _ = write!(sdp, " {pt}");
    }
    sdp.push_str("\r\n");
    for Audio { pt, codec } in codecs {
        if *codec == Codec::Opus {
            // Mono speech, at any bandwidth up to fullband.
            let _ = write!(
                sdp,
                "a=rtpmap:{pt} opus/48000/2\r\na=fmtp:{pt} maxplaybackrate=48000; sprop-maxcapturerate=48000; stereo=0; sprop-stereo=0\r\n"
            );
            continue;
        }
        let _ = write!(sdp, "a=rtpmap:{pt} {}/{}\r\n", codec.name(), codec.clock());
        if let Codec::Amr { modes } | Codec::AmrWb { modes } = codec {
            let _ = write!(sdp, "a=fmtp:{pt} octet-align=1");
            if *modes != ALL_MODES {
                let modes = (0..9)
                    .filter(|mode| modes & (1 << mode) != 0)
                    .map(|mode| mode.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                let _ = write!(sdp, "; mode-set={modes}");
            }
            sdp.push_str("\r\n");
        }
        if let Codec::Evs {
            br: (low, high),
            bw: (narrow, wide),
            hf_only,
        } = codec
        {
            let rate = |rate: u16| {
                if rate.is_multiple_of(10) {
                    (rate / 10).to_string()
                } else {
                    format!("{}.{}", rate / 10, rate % 10)
                }
            };
            let mut br = rate(*low);
            if high != low {
                br = format!("{br}-{}", rate(*high));
            }
            let mut bw = EVS_BANDS[usize::from(*narrow)].to_owned();
            if wide != narrow {
                bw = format!("{bw}-{}", EVS_BANDS[usize::from(*wide)]);
            }
            let _ = write!(sdp, "a=fmtp:{pt} br={br}; bw={bw}; max-red=0");
            if *hf_only {
                sdp.push_str("; hf-only=1");
            }
            sdp.push_str("\r\n");
        }
    }
    if let Some(pt) = events {
        let _ = write!(
            sdp,
            "a=rtpmap:{pt} telephone-event/8000\r\na=fmtp:{pt} 0-15\r\n"
        );
    }
    let _ = write!(sdp, "a={direction}\r\n");
    sdp
}

#[cfg(test)]
mod tests {
    use super::*;

    const NB: Prefs = Prefs {
        amr_wb: false,
        evs: false,
        opus: false,
    };
    const WB: Prefs = Prefs {
        amr_wb: true,
        evs: false,
        opus: false,
    };
    const ALL: Prefs = Prefs {
        amr_wb: true,
        evs: true,
        opus: true,
    };

    #[test]
    fn local_pcmu_and_ims_amr_are_negotiated_independently() -> Result<()> {
        for pt in [0, 96] {
            let phone = format!(
                "v=0\r\nc=IN IP4 192.0.2.1\r\nm=audio 1234 RTP/AVP 9 8 {pt}\r\na=rtpmap:9 G722/8000\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:{pt} PCMU/8000/1\r\n"
            );
            let expected = Audio {
                pt,
                codec: Codec::Pcmu,
            };
            let local = Description::parse(phone.as_bytes(), Side::Local, false)?;
            assert_eq!(local.audio, expected);
            assert!(
                local
                    .answer("127.0.0.1:12000".parse()?)
                    .contains(&format!("m=audio 12000 RTP/AVP {pt}\r\n"))
            );
        }

        let offer = offer_with("[::1]:52000".parse()?, Side::Upstream, NB);
        assert!(offer.contains("m=audio 52000 RTP/AVP 118 0 101\r\n"));
        assert!(offer.contains("a=fmtp:118 octet-align=1\r\n"));
        let ims = b"v=0\r\nc=IN IP6 ::1\r\nm=audio 6000 RTP/AVP 110 0\r\na=rtpmap:110 AMR/8000/1\r\na=fmtp:110 octet-align=1;mode-set=2\r\n";
        let parsed = Description::parse_with(ims, Side::Upstream, true, NB)?;
        let amr = Codec::Amr { modes: 1 << 2 };
        assert_eq!(
            parsed.audio,
            Audio {
                pt: 110,
                codec: amr
            }
        );
        assert_eq!(parsed.received_codec(110), Some(amr));
        assert_eq!(parsed.received_codec(AMR_PT), Some(amr));
        assert_eq!(parsed.received_codec(0), Some(Codec::Pcmu));
        Ok(())
    }

    #[test]
    fn update_answer_bumps_version_and_meets_preconditions() -> Result<()> {
        let update = b"v=0\r\no=- 5 6 IN IP6 ::2\r\ns=-\r\nc=IN IP6 ::2\r\nt=0 0\r\nm=audio 7000 RTP/AVP 118 101\r\na=rtpmap:118 AMR/8000\r\na=fmtp:118 octet-align=1;mode-set=7\r\na=rtpmap:101 telephone-event/8000\r\na=curr:qos local sendrecv\r\na=curr:qos remote none\r\na=des:qos mandatory local sendrecv\r\na=des:qos mandatory remote sendrecv\r\na=sendrecv\r\n";
        let offer = Description::parse_with(update, Side::Upstream, false, WB)?;
        assert_eq!(offer.remote, "[::2]:7000".parse()?);
        let answer = offer.answer_update("[::1]:52000".parse()?, 2, update);
        assert!(answer.contains("o=JioCall 1 2 IN IP6 ::1\r\n"));
        assert!(answer.contains("m=audio 52000 RTP/AVP 118 101\r\n"));
        for line in [
            "a=curr:qos remote sendrecv\r\n",
            "a=curr:qos local sendrecv\r\n",
            "a=des:qos mandatory remote sendrecv\r\n",
            "a=des:qos mandatory local sendrecv\r\n",
        ] {
            assert!(answer.contains(line), "missing {line:?} in {answer}");
        }
        let plain = b"v=0\r\nc=IN IP6 ::2\r\nm=audio 7000 RTP/AVP 0\r\n";
        let answer = Description::parse_with(plain, Side::Upstream, false, WB)?.answer_update(
            "[::1]:52000".parse()?,
            3,
            plain,
        );
        assert!(!answer.contains("qos"));
        Ok(())
    }

    #[test]
    fn wideband_offer_leaves_out_amr_nb() -> Result<()> {
        let offer = offer_with("[::1]:52000".parse()?, Side::Upstream, WB);
        assert!(
            offer.contains("m=audio 52000 RTP/AVP 96 0 101\r\n"),
            "{offer}"
        );
        assert!(offer.contains("a=rtpmap:96 AMR-WB/16000\r\na=fmtp:96 octet-align=1\r\n"));
        assert!(!offer.contains("AMR/8000"), "{offer}");
        let local = offer_with("192.0.2.1:4000".parse()?, Side::Local, WB);
        assert!(local.contains("m=audio 4000 RTP/AVP 0 101\r\n"));
        Ok(())
    }

    #[test]
    fn jio_wideband_update_is_answered_in_kind() -> Result<()> {
        // The UPDATE Jio sent during a Jio-to-Jio call (2026-12-07 trace).
        let update = b"v=0\r\no=- 1 2 IN IP6 2405:200:340:267:21::21\r\ns=-\r\nc=IN IP6 2405:200:340:267:21::21\r\nt=0 0\r\nm=audio 10930 RTP/AVP 96\r\na=rtpmap:96 AMR-WB/16000\r\na=fmtp:96 octet-align=1;mode-set=0,1,2,3;mode-change-capability=2\r\na=sendrecv\r\n";
        let offer = Description::parse_with(update, Side::Upstream, false, WB)?;
        assert_eq!(
            offer.audio,
            Audio {
                pt: 96,
                codec: Codec::AmrWb { modes: 0b1111 }
            }
        );
        let answer = offer.answer_update("[::1]:52000".parse()?, 2, update);
        assert!(answer.contains("m=audio 52000 RTP/AVP 96\r\n"), "{answer}");
        assert!(
            answer.contains(
                "a=rtpmap:96 AMR-WB/16000\r\na=fmtp:96 octet-align=1; mode-set=0,1,2,3\r\n"
            )
        );
        // With AMR-WB turned off the same offer has nothing we can take.
        assert!(Description::parse_with(update, Side::Upstream, false, NB).is_err());
        Ok(())
    }

    #[test]
    fn answer_keeps_every_offered_codec_for_mid_call_switches() -> Result<()> {
        let answer = b"v=0\r\nc=IN IP6 ::2\r\nm=audio 7000 RTP/AVP 96 118 0 101\r\na=rtpmap:96 AMR-WB/16000\r\na=fmtp:96 octet-align=1\r\na=rtpmap:118 AMR/8000\r\na=fmtp:118 octet-align=1\r\na=rtpmap:101 telephone-event/8000\r\n";
        let parsed = Description::parse_with(answer, Side::Upstream, true, WB)?;
        assert_eq!(
            parsed.received_codec(96),
            Some(Codec::AmrWb { modes: ALL_MODES })
        );
        assert_eq!(
            parsed.received_codec(118),
            Some(Codec::Amr { modes: ALL_MODES })
        );
        assert_eq!(parsed.received_codec(0), Some(Codec::Pcmu));
        assert_eq!(parsed.events, Some(101));
        // AMR-WB mode 8 is valid; mode 9 (SID) is not a mode-set value.
        let bad = b"v=0\r\nc=IN IP6 ::2\r\nm=audio 7000 RTP/AVP 96\r\na=rtpmap:96 AMR-WB/16000\r\na=fmtp:96 octet-align=1;mode-set=9\r\n";
        assert!(Description::parse_with(bad, Side::Upstream, true, WB).is_err());
        Ok(())
    }

    #[test]
    fn local_l16_is_accepted_for_the_diagnostic_leg() -> Result<()> {
        let sdp = offer_l16("127.0.0.1:4000".parse()?);
        assert!(
            sdp.contains("m=audio 4000 RTP/AVP 97\r\na=rtpmap:97 L16/16000\r\n"),
            "{sdp}"
        );
        let parsed = Description::parse(sdp.as_bytes(), Side::Local, false)?;
        assert_eq!(parsed.audio.codec, Codec::L16);
        Ok(())
    }

    #[test]
    fn evs_is_offered_first_when_enabled() -> Result<()> {
        let offer = offer_with("[::1]:52000".parse()?, Side::Upstream, ALL);
        assert!(
            offer.contains("m=audio 52000 RTP/AVP 110 96 0 101\r\n"),
            "{offer}"
        );
        assert!(offer.contains(
            "a=rtpmap:110 EVS/16000\r\na=fmtp:110 br=5.9-24.4; bw=nb-swb; max-red=0\r\na=rtpmap:96 AMR-WB/16000\r\n"
        ));
        let local = offer_with("192.0.2.1:4000".parse()?, Side::Local, ALL);
        assert!(!local.contains("EVS"));
        Ok(())
    }

    #[test]
    fn jio_evs_answer_and_update_are_accepted() -> Result<()> {
        // Jio's 183 to an EVS-first offer during a Jio-to-Jio call (2026-12-07 trace).
        let answer = b"v=0\r\nc=IN IP6 2405:200:615:1586::11\r\nm=audio 63476 RTP/AVP 110 101\r\nb=AS:50\r\na=rtpmap:110 EVS/16000\r\na=fmtp:110 bw=nb-swb;br=5.9-24.4;max-red=0;evs-mode-switch=0;cmr=-1\r\na=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-15\r\na=sendrecv\r\n";
        let parsed = Description::parse_with(answer, Side::Upstream, true, ALL)?;
        let evs = Codec::Evs {
            br: (59, 244),
            bw: (0, 2),
            hf_only: false,
        };
        assert_eq!(
            parsed.audio,
            Audio {
                pt: 110,
                codec: evs
            }
        );
        assert_eq!(evs.evs_rate(), Some(24_400));
        assert_eq!(evs.evs_band(), 2);
        assert_eq!(parsed.events, Some(101));
        // The same SDP arrives as an UPDATE offer; the answer keeps EVS.
        let offer = Description::parse_with(answer, Side::Upstream, false, ALL)?;
        let reply = offer.answer_update("[::1]:52000".parse()?, 3, answer);
        assert!(
            reply.contains("m=audio 52000 RTP/AVP 110 101\r\n"),
            "{reply}"
        );
        assert!(reply.contains(
            "a=rtpmap:110 EVS/16000\r\na=fmtp:110 br=5.9-24.4; bw=nb-swb; max-red=0\r\n"
        ));
        // With EVS turned off it is not accepted.
        assert!(Description::parse_with(answer, Side::Upstream, true, WB).is_err());
        Ok(())
    }

    #[test]
    fn phone_leg_prefers_opus_wherever_it_is_listed() -> Result<()> {
        // A Grandstream offer with its default codec order: G.722, Opus, PCMU, PCMA.
        let phone = b"v=0\r\nc=IN IP4 192.0.2.1\r\nm=audio 1234 RTP/AVP 9 123 0 8 101\r\na=rtpmap:9 G722/8000\r\na=rtpmap:123 opus/48000/2\r\na=fmtp:123 maxplaybackrate=16000\r\na=rtpmap:0 PCMU/8000\r\na=rtpmap:8 PCMA/8000\r\na=rtpmap:101 telephone-event/8000\r\n";
        let local = Description::parse_with(phone, Side::Local, false, ALL)?;
        assert_eq!(
            local.audio,
            Audio {
                pt: 123,
                codec: Codec::Opus
            }
        );
        let answer = local.answer("127.0.0.1:12000".parse()?);
        assert!(
            answer.contains("m=audio 12000 RTP/AVP 123 101\r\na=rtpmap:123 opus/48000/2\r\n"),
            "{answer}"
        );
        // With OPUS=0 the same offer gets PCMU.
        let local = Description::parse_with(phone, Side::Local, false, WB)?;
        assert_eq!(local.audio.codec, Codec::Pcmu);
        // IMS never gets Opus.
        assert!(
            Description::parse_with(phone, Side::Upstream, false, ALL)?
                .audio
                .codec
                != Codec::Opus
        );

        // Toward the phone: Opus first, then PCMU.
        let offer = offer_with("192.0.2.1:4000".parse()?, Side::Local, ALL);
        assert!(
            offer.contains("m=audio 4000 RTP/AVP 123 0 101\r\n"),
            "{offer}"
        );
        assert!(offer.contains("a=rtpmap:123 opus/48000/2\r\na=fmtp:123 maxplaybackrate=48000;"));
        // The phone's answer may number Opus differently.
        let reply = b"v=0\r\nc=IN IP4 192.0.2.1\r\nm=audio 1234 RTP/AVP 111\r\na=rtpmap:111 OPUS/48000/2\r\n";
        let parsed = Description::parse_with(reply, Side::Local, true, ALL)?;
        assert_eq!(parsed.received_codec(111), Some(Codec::Opus));
        assert_eq!(Codec::Opus.clock(), 48_000);
        Ok(())
    }

    #[test]
    fn evs_parameters_choose_what_to_send() {
        let rate = |fmtp: &str| evs_params(fmtp).and_then(Codec::evs_rate);
        assert_eq!(rate(""), Some(24_400));
        assert_eq!(rate("br=9.6-13.2"), Some(13_200));
        assert_eq!(rate("br=13.2"), Some(13_200));
        assert_eq!(rate("br=13.2-128; br-recv=7.2-16.4"), Some(16_400));
        assert_eq!(rate("br=5.9"), None);
        assert_eq!(rate("br=24.4; evs-mode-switch=1"), None);
        assert_eq!(rate("br=12"), None);
        assert_eq!(evs_params("bw=nb").map(Codec::evs_band), Some(0));
        assert_eq!(
            evs_params("hf-only=1; bw=swb"),
            Some(Codec::Evs {
                br: (59, 1280),
                bw: (2, 2),
                hf_only: true
            })
        );
    }
}
