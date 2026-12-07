use std::{
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::UdpSocket,
    sync::watch,
    time::{Instant, MissedTickBehavior, interval},
};

use crate::{
    config::{Network, SipConfig},
    invite::{Invitation, InviteEvent},
    rtp::{Packet, Relay, Sequencer},
    sdp::{self, Description, L16_PT, Side},
    sip::{self, Frame, INVITE_TIMEOUT, Message},
    upstream::{ALLOW, Registration, Upstream},
};

/// The diagnostic leg runs at 16 kHz (L16), so a wideband IMS call keeps its full band.
const RATE: u32 = 16_000;
/// Samples in 20 ms at `RATE`.
const SAMPLES: usize = 320;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Play {
    Wait,
    Early,
    Answered,
    Stop,
}

/// A short melody, then a 3-second sweep from 300 Hz to 7 kHz: on a wideband call the
/// sweep stays audible to the end; on a narrowband one it fades out above about 3.4 kHz.
fn melody() -> Vec<i16> {
    let notes = [
        (523, 300),
        (523, 300),
        (784, 300),
        (784, 300),
        (880, 300),
        (880, 300),
        (784, 600),
        (698, 300),
        (698, 300),
        (659, 300),
        (659, 300),
        (587, 300),
        (587, 300),
        (523, 600),
    ];
    let rate = f64::from(RATE);
    let mut audio = Vec::new();
    for (hz, ms) in notes {
        audio.extend((0..RATE as usize / 1000 * ms).map(|i| {
            let phase = std::f64::consts::TAU * f64::from(hz) * i as f64 / rate;
            (12800.0 * phase.sin()) as i16
        }));
        audio.extend([0; SAMPLES]);
    }
    audio.extend([0; 10 * SAMPLES]);
    let (start, end, seconds) = (300.0f64, 7000.0f64, 3.0);
    let growth = (end / start).ln() / seconds;
    audio.extend((0..(seconds * rate) as usize).map(|i| {
        let t = i as f64 / rate;
        let phase = std::f64::consts::TAU * start * ((growth * t).exp() - 1.0) / growth;
        (9000.0 * phase.sin()) as i16
    }));
    let frames = audio.len().div_ceil(SAMPLES);
    audio.resize(frames * SAMPLES, 0);
    audio
}

async fn audio(
    socket: UdpSocket,
    relay: SocketAddr,
    mut play: watch::Receiver<Play>,
) -> Result<Vec<u8>> {
    let melody = melody();
    let melody_frames = melody.len() / SAMPLES;
    let mut ticks = interval(Duration::from_millis(20));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut mode = Play::Wait;
    let mut frame = 0;
    let mut ts = 0u32;
    let mut seq = Sequencer::new();
    let mut packet = [0; 4096];
    let mut recording = Vec::new();
    loop {
        tokio::select! {
            result = play.changed() => {
                if result.is_err() { return Ok(recording); }
                mode = *play.borrow_and_update();
                if mode == Play::Stop { return Ok(recording); }
                frame = 0;
            }
            received = socket.recv_from(&mut packet) => {
                let (len, peer) = received?;
                if recording.len() < 4_000_000 && peer == relay && let Some(packet) = Packet::parse(&packet[..len]) && packet.pt == L16_PT {
                    // L16 is big-endian on the wire; WAV is little-endian.
                    recording.extend(packet.payload.chunks_exact(2).flat_map(|pair| [pair[1], pair[0]]));
                }
            }
            _ = ticks.tick() => {
                let second = melody_frames + 750;
                let index = match mode {
                    Play::Early | Play::Answered if frame < melody_frames => Some(frame),
                    Play::Answered if (second..second + melody_frames).contains(&frame) => Some(frame - second),
                    Play::Answered if frame >= second + melody_frames + 100 => return Ok(recording),
                    _ => None,
                };
                if let Some(index) = index {
                    let offset = index * SAMPLES;
                    let payload: Vec<u8> = melody[offset..offset + SAMPLES].iter().flat_map(|sample| sample.to_be_bytes()).collect();
                    let bytes = seq.packet(L16_PT, index == 0, ts, &payload);
                    socket.send_to(&bytes, relay).await?;
                }
                ts = ts.wrapping_add(SAMPLES as u32);
                frame += 1;
            }
        }
    }
}

async fn wav(path: &Path, mut pcm: Vec<u8>) -> Result<()> {
    let size = u32::try_from(pcm.len())?;
    let mut file = Vec::with_capacity(44 + pcm.len());
    file.extend_from_slice(b"RIFF");
    file.extend_from_slice(&(36 + size).to_le_bytes());
    file.extend_from_slice(b"WAVEfmt ");
    file.extend_from_slice(&16u32.to_le_bytes());
    file.extend_from_slice(&1u16.to_le_bytes());
    file.extend_from_slice(&1u16.to_le_bytes());
    file.extend_from_slice(&RATE.to_le_bytes());
    file.extend_from_slice(&(2 * RATE).to_le_bytes());
    file.extend_from_slice(&2u16.to_le_bytes());
    file.extend_from_slice(&16u16.to_le_bytes());
    file.extend_from_slice(b"data");
    file.extend_from_slice(&size.to_le_bytes());
    file.append(&mut pcm);
    tokio::fs::write(path, file)
        .await
        .context("writing call recording")
}

/// What the session does next.
enum Next {
    Wait,
    Call(String, PathBuf),
    Answer(Message),
    Quit,
}

/// Places test calls on one IMS registration: the first call from the command line (none
/// when NUMBER is `-`), then one for each `NUMBER [WAV_PATH]` line on stdin. In between, it
/// answers incoming calls the same way: melody, sweep, and a recording of the caller.
/// Provisioning and registering once keeps Jio from throttling repeated logins. Returns when
/// stdin closes, with the last call's result.
pub async fn session(
    cfg: &SipConfig,
    net: &Network,
    instance: &str,
    number: &str,
    recording: &Path,
) -> Result<()> {
    let mut upstream = Upstream::connect(cfg, net, instance).await?;
    let mut registration = Registration::new(cfg);
    registration.initial(cfg, &mut upstream).await?;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut next = if number == "-" {
        Next::Wait
    } else {
        Next::Call(number.to_owned(), recording.to_owned())
    };
    let mut last = Ok(());
    let mut incoming = 0;
    loop {
        match next {
            Next::Quit => return last,
            Next::Call(number, path) => {
                last = call(cfg, net, &mut upstream, &mut registration, &number, &path).await;
            }
            Next::Answer(invite) => {
                incoming += 1;
                let path = recording.with_file_name(format!("incoming-{incoming}.wav"));
                last = answer(cfg, net, &mut upstream, &mut registration, invite, &path).await;
            }
            Next::Wait => {}
        }
        if let Err(error) = &last {
            eprintln!("Call failed: {error:#}");
        }
        eprintln!(
            "Registered and answering incoming calls. To call out: a line with NUMBER [WAV_PATH] on stdin"
        );
        next = idle(cfg, &mut upstream, &mut registration, &mut lines, recording).await?;
    }
}

/// Keeps the registration alive until the next call is requested.
async fn idle(
    cfg: &SipConfig,
    upstream: &mut Upstream,
    registration: &mut Registration,
    lines: &mut tokio::io::Lines<BufReader<tokio::io::Stdin>>,
    recording: &Path,
) -> Result<Next> {
    let mut ticks = interval(Duration::from_millis(100));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let stop = crate::shutdown();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Ok(Some(line)) = line else { return Ok(Next::Quit) };
                let mut words = line.split_whitespace();
                if let Some(number) = words.next() {
                    let path = words.next().map_or_else(|| recording.to_owned(), PathBuf::from);
                    return Ok(Next::Call(number.to_owned(), path));
                }
            }
            _ = &mut stop => return Ok(Next::Quit),
            now = ticks.tick() => {
                if let Some(msg) = registration.tick(cfg, &upstream.endpoint, now)? { upstream.send(&msg).await?; }
            }
            frame = upstream.recv() => {
                let msg = match frame? {
                    Frame::Ping => { upstream.pong().await?; continue; }
                    Frame::Message(msg) => msg,
                };
                if msg.status().is_some() && msg.cseq().is_some_and(|(_, method)| method == "REGISTER") {
                    if let Some(request) = registration.handle(cfg, &upstream.endpoint, &msg)? { upstream.send(&request).await?; }
                    continue;
                }
                if msg.method() == Some("INVITE")
                    && msg.valid_request()
                    && msg.header("To").and_then(|to| sip::parameter(to, "tag")).is_none()
                {
                    return Ok(Next::Answer(msg));
                }
                if let Some(method) = msg.method() && msg.valid_request() && method != "ACK" {
                    let (status, reason) = match method {
                        "OPTIONS" => (200, "OK"),
                        _ => (481, "Call/Transaction Does Not Exist"),
                    };
                    upstream.send(&Message::response(&msg, status, reason, Some(&sip::id()))).await?;
                }
            }
        }
    }
}

/// Answers a mid-dialog UPDATE or re-INVITE that carries an SDP offer: IMS switches codec
/// with these (on the early dialog too), and rejecting them fails the call.
fn update_reply(
    method: &str,
    msg: &Message,
    relay: &Relay,
    upstream: &Upstream,
    sdp_version: &mut u32,
) -> Message {
    match Description::parse(&msg.body, Side::Upstream, false) {
        Ok(media) if relay.set(Side::Upstream, media).is_ok() => {
            *sdp_version += 1;
            eprintln!("{method} from IMS: media now {}", media.audio.codec.name());
            let mut reply = Message::response(msg, 200, "OK", None);
            reply.add("Contact", &upstream.endpoint.contact);
            reply.add("Allow", ALLOW);
            reply.set_sdp(media.answer_update(relay.upstream, *sdp_version, &msg.body));
            reply
        }
        _ => Message::response(msg, 488, "Not Acceptable Here", None),
    }
}

/// Answers an incoming call with the caller's best codec this proxy supports, plays the
/// melody and sweep, records the caller, and hangs up (unless the caller does first).
async fn answer(
    cfg: &SipConfig,
    net: &Network,
    upstream: &mut Upstream,
    registration: &mut Registration,
    invite: Message,
    recording: &Path,
) -> Result<()> {
    let tag = sip::id();
    let unsupported = invite
        .values("Require")
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .find(|value| !value.eq_ignore_ascii_case("100rel") && !value.eq_ignore_ascii_case("timer"))
        .map(str::to_owned);
    if let Some(extension) = unsupported {
        let mut reply = Message::response(&invite, 420, "Bad Extension", Some(&tag));
        reply.add("Unsupported", &extension);
        upstream.send(&reply).await?;
        bail!("incoming INVITE requires {extension}");
    }
    let body = String::from_utf8_lossy(&invite.body);
    let offered: Vec<&str> = body
        .lines()
        .filter_map(|line| line.trim().strip_prefix("a=rtpmap:"))
        .filter_map(|map| map.split_whitespace().nth(1))
        .map(|name| name.split('/').next().unwrap_or(name))
        .collect();
    let media = match Description::parse(&invite.body, Side::Upstream, false) {
        Ok(media) => media,
        Err(error) => {
            upstream
                .send(&Message::response(
                    &invite,
                    488,
                    "Not Acceptable Here",
                    Some(&tag),
                ))
                .await?;
            bail!("incoming call offered {offered:?}: {error:#}");
        }
    };
    eprintln!(
        "Incoming call: offered {}; answering with {}",
        offered.join(" "),
        media.audio.codec.name()
    );
    let relay = Relay::bind(
        Ipv4Addr::LOCALHOST.into(),
        upstream.endpoint.addr.ip(),
        net.rtp_port,
    )
    .await?;
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let local = sdp::offer_l16(socket.local_addr()?);
    relay.set(
        Side::Local,
        Description::parse(local.as_bytes(), Side::Local, false)?,
    )?;
    relay.set(Side::Upstream, media)?;
    let (play, receive) = watch::channel(Play::Wait);
    let mut audio = Box::pin(audio(socket, relay.local, receive));
    // The audio task acts on changes, so the answered state is sent rather than initial.
    let _ = play.send(Play::Answered);
    let mut dialog = sip::Dialog::incoming(&invite, &tag);
    let mut ok = Message::response(&invite, 200, "OK", Some(&tag));
    ok.add("Contact", &upstream.endpoint.contact);
    ok.add("Allow", ALLOW);
    ok.set_sdp(media.answer(relay.upstream));
    upstream.send(&ok).await?;
    eprintln!("Call answered, playing test melody and recording audio");
    let call_id = invite.header("Call-ID").unwrap_or_default().to_owned();
    let mut sdp_version = 1;
    let mut acked = false;
    let mut resend = Instant::now() + Duration::from_millis(500);
    let mut resends = 0;
    let mut ticks = interval(Duration::from_millis(100));
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let stop = crate::shutdown();
    tokio::pin!(stop);
    let mut saved = None;
    let mut remote_ended = false;
    let result = async {
        loop {
            tokio::select! {
                pcm = &mut audio => { saved = Some(pcm); break; }
                _ = &mut stop => break,
                now = ticks.tick() => {
                    if let Some(msg) = registration.tick(cfg, &upstream.endpoint, now)? { upstream.send(&msg).await?; }
                    // Retransmit the 2xx until the ACK arrives (RFC 3261 13.3.1.4).
                    if !acked && now >= resend && resends < 7 {
                        upstream.send(&ok).await?;
                        resends += 1;
                        resend = now + Duration::from_millis(500 << resends.min(3));
                    }
                }
                frame = upstream.recv() => {
                    let msg = match frame? {
                        Frame::Ping => { upstream.pong().await?; continue; }
                        Frame::Message(msg) => msg,
                    };
                    if msg.status().is_some() {
                        if msg.cseq().is_some_and(|(_, method)| method == "REGISTER")
                            && let Some(request) = registration.handle(cfg, &upstream.endpoint, &msg)?
                        {
                            upstream.send(&request).await?;
                        }
                        continue;
                    }
                    let Some(method) = msg.method() else { continue };
                    if !msg.valid_request() { continue; }
                    let ours = msg.header("Call-ID") == Some(call_id.as_str());
                    if method == "ACK" { acked |= ours; continue; }
                    let reply = match method {
                        "OPTIONS" => Message::response(&msg, 200, "OK", Some(&sip::id())),
                        "BYE" | "CANCEL" if ours => Message::response(&msg, 200, "OK", None),
                        "UPDATE" | "INVITE" if ours && !msg.body.is_empty() => {
                            update_reply(method, &msg, &relay, upstream, &mut sdp_version)
                        }
                        "UPDATE" if ours => Message::response(&msg, 200, "OK", None),
                        "INVITE" => Message::response(&msg, 486, "Busy Here", Some(&sip::id())),
                        _ => Message::response(&msg, 481, "Call/Transaction Does Not Exist", Some(&sip::id())),
                    };
                    upstream.send(&reply).await?;
                    if method == "BYE" && ours { remote_ended = true; break; }
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if !remote_ended {
        let _ = upstream
            .send(&dialog.next_request(&upstream.endpoint, "BYE"))
            .await;
    }
    let pcm = if let Some(pcm) = saved {
        pcm?
    } else {
        let _ = play.send(Play::Stop);
        audio.await?
    };
    relay.stop().await;
    if !pcm.is_empty() {
        wav(recording, pcm).await?;
        eprintln!("Recording saved to {}", recording.display());
    }
    result
}

async fn call(
    cfg: &SipConfig,
    net: &Network,
    upstream: &mut Upstream,
    registration: &mut Registration,
    number: &str,
    recording: &Path,
) -> Result<()> {
    let target = sip::target_uri(number, cfg.domain())?;
    let relay = Relay::bind(
        Ipv4Addr::LOCALHOST.into(),
        upstream.endpoint.addr.ip(),
        net.rtp_port,
    )
    .await?;
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let local = sdp::offer_l16(socket.local_addr()?);
    relay.set(
        Side::Local,
        Description::parse(local.as_bytes(), Side::Local, false)?,
    )?;
    let (play, receive) = watch::channel(Play::Wait);
    let mut audio = Box::pin(audio(socket, relay.local, receive));
    let mut invite = Invitation::new(
        &upstream.endpoint,
        &cfg.public_id,
        &target,
        sdp::offer(relay.upstream, Side::Upstream),
        true,
    );
    upstream.send(&invite.request).await?;
    let mut ticks = interval(Duration::from_millis(100));
    let mut has_media = false;
    let mut answered = false;
    let mut cancelling = false;
    let mut deadline = Instant::now() + INVITE_TIMEOUT;
    let mut failure = None;
    let stop = crate::shutdown();
    tokio::pin!(stop);
    let mut saved = None;
    let mut remote_ended = false;
    let mut sdp_version = 1;
    let result = async {
        loop {
            tokio::select! {
                pcm = &mut audio => {
                    saved = Some(pcm);
                    break;
                }
                _ = &mut stop, if !cancelling => {
                    if answered { break; }
                    cancelling = true;
                    deadline = Instant::now() + Duration::from_secs(5);
                    if let Some(cancel) = invite.cancel() { upstream.send(&cancel).await?; }
                }
                now = ticks.tick() => {
                    if let Some(msg) = registration.tick(cfg, &upstream.endpoint, now)? { upstream.send(&msg).await?; }
                    if !answered && now >= deadline {
                        if cancelling { break; }
                        failure = Some(anyhow::anyhow!("INVITE timed out"));
                        cancelling = true;
                        deadline = now + Duration::from_secs(5);
                        if let Some(cancel) = invite.cancel() { upstream.send(&cancel).await?; }
                    }
                }
                frame = upstream.recv() => {
                    let msg = match frame? {
                        Frame::Ping => { upstream.pong().await?; continue; }
                        Frame::Message(msg) => msg,
                    };
                    if msg.status().is_some() && msg.cseq().is_some_and(|(_, method)| method == "REGISTER") {
                        if let Some(request) = registration.handle(cfg, &upstream.endpoint, &msg)? { upstream.send(&request).await?; }
                        continue;
                    }
                    if let Some(method) = msg.method() {
                        if !msg.valid_request() || method == "ACK" { continue; }
                        // IMS sends UPDATEs on the early dialog too (before the 2xx), for
                        // example to switch between AMR and AMR-WB while the far end rings.
                        // Rejecting them makes IMS fail the call with a 500.
                        let ours = msg.header("Call-ID") == invite.request.header("Call-ID");
                        let reply = match method {
                            "OPTIONS" => Message::response(&msg, 200, "OK", Some(&sip::id())),
                            "BYE" if ours => Message::response(&msg, 200, "OK", None),
                            "UPDATE" | "INVITE" if ours && !msg.body.is_empty() => {
                                let reply = update_reply(method, &msg, &relay, upstream, &mut sdp_version);
                                has_media |= reply.status().is_some_and(|(status, _)| status == 200);
                                reply
                            }
                            "UPDATE" if ours => Message::response(&msg, 200, "OK", None),
                            _ => Message::response(&msg, 481, "Call/Transaction Does Not Exist", Some(&sip::id())),
                        };
                        upstream.send(&reply).await?;
                        if method == "BYE" && ours { remote_ended = true; break; }
                        continue;
                    }
                    let (event, requests) = invite.handle(&msg, Some(cfg))?;
                    for request in requests { upstream.send(&request).await?; }
                    match event {
                        InviteEvent::Progress(code) if code > 100 && !msg.body.is_empty() && !answered && !cancelling => {
                            if let Ok(remote) = Description::parse(&msg.body, Side::Upstream, true) && relay.set(Side::Upstream, remote).is_ok() {
                                eprintln!("{code} from IMS: media {}", remote.audio.codec.name());
                                has_media = true;
                                play.send_if_modified(|state| {
                                    if *state == Play::Wait { *state = Play::Early; true } else { false }
                                });
                            }
                        }
                        InviteEvent::Retry => {
                            relay.clear(Side::Upstream);
                            has_media = false;
                            let _ = play.send(Play::Wait);
                        }
                        InviteEvent::Answer => {
                            if cancelling { break; }
                            if !msg.body.is_empty() {
                                let remote = Description::parse(&msg.body, Side::Upstream, true)?;
                                eprintln!("Answer from IMS: media {}", remote.audio.codec.name());
                                relay.set(Side::Upstream, remote)?;
                                has_media = true;
                            }
                            ensure!(has_media, "no RTP session established");
                            answered = true;
                            eprintln!("Call answered, playing test melody and recording audio");
                            let _ = play.send(Play::Answered);
                        }
                        InviteEvent::Reject(code) if !cancelling => bail!("INVITE failed with SIP {code}"),
                        InviteEvent::Reject(_) => break,
                        _ => {}
                    }
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    }.await;
    if !remote_ended && let Some(bye) = invite.bye() {
        let _ = upstream.send(&bye).await;
    }
    let pcm = if let Some(pcm) = saved {
        pcm?
    } else {
        let _ = play.send(Play::Stop);
        audio.await?
    };
    relay.stop().await;
    if !pcm.is_empty() {
        wav(recording, pcm).await?;
        eprintln!("Recording saved to {}", recording.display());
    }
    if let Some(error) = failure {
        return Err(error);
    }
    result
}
