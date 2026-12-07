//! Opus (RFC 6716) from libopus, for the phone leg. Its RTP clock is always 48 kHz
//! (RFC 7587); the codec itself runs at the PCM rate of the other leg (8, 16 or 48 kHz),
//! so no resampling is needed on either side.

use std::{ffi::c_int, ptr::NonNull};

use anyhow::{Result, bail};

#[allow(non_upper_case_globals, non_camel_case_types, dead_code)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/opus.rs"));
}

/// Bit rate the encoder aims for. On a LAN this costs nothing, and it keeps
/// super-wideband speech transparent.
const BITRATE: c_int = 32_000;
/// The longest Opus packet is 120 ms.
const MAX_PACKET_MS: usize = 120;
/// The largest Opus frame is 1275 bytes (RFC 6716 §3.4, R5).
const MAX_BYTES: usize = 1275;

fn check_rate(rate: u32) -> Result<c_int> {
    match rate {
        8_000 | 12_000 | 16_000 | 24_000 | 48_000 => Ok(rate as c_int),
        _ => bail!("unsupported Opus PCM rate {rate}"),
    }
}

pub struct OpusEncoder {
    state: NonNull<ffi::OpusEncoder>,
    rate: u32,
}

// The state is an independent allocation used only through &mut self.
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    /// A mono speech encoder taking 20 ms frames of `rate` Hz audio.
    pub fn new(rate: u32) -> Result<Self> {
        let fs = check_rate(rate)?;
        let mut error = 0;
        // Returns an owned state, or null with `error` set.
        let state = unsafe {
            ffi::opus_encoder_create(fs, 1, ffi::OPUS_APPLICATION_VOIP as c_int, &mut error)
        };
        let Some(state) = NonNull::new(state).filter(|_| error == ffi::OPUS_OK as c_int) else {
            bail!("creating Opus encoder: error {error}");
        };
        let encoder = Self { state, rate };
        for (request, value) in [
            (ffi::OPUS_SET_BITRATE_REQUEST, BITRATE),
            (
                ffi::OPUS_SET_SIGNAL_REQUEST,
                ffi::OPUS_SIGNAL_VOICE as c_int,
            ),
        ] {
            // Both requests take one opus_int32 argument.
            let status =
                unsafe { ffi::opus_encoder_ctl(encoder.state.as_ptr(), request as c_int, value) };
            if status != ffi::OPUS_OK as c_int {
                bail!("configuring Opus encoder: error {status}");
            }
        }
        Ok(encoder)
    }

    /// Samples in one 20 ms frame.
    pub fn samples(&self) -> usize {
        self.rate as usize / 50
    }

    /// Encodes 20 ms of audio into one RTP payload.
    pub fn encode(&mut self, pcm: &[i16]) -> Vec<u8> {
        assert_eq!(pcm.len(), self.samples());
        let mut packet = vec![0u8; MAX_BYTES];
        // The frame size is a valid 20 ms frame for this rate; `packet` holds MAX_BYTES.
        let bytes = unsafe {
            ffi::opus_encode(
                self.state.as_ptr(),
                pcm.as_ptr(),
                pcm.len() as c_int,
                packet.as_mut_ptr(),
                MAX_BYTES as i32,
            )
        };
        packet.truncate(usize::try_from(bytes).unwrap_or(0));
        packet
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        unsafe { ffi::opus_encoder_destroy(self.state.as_ptr()) }
    }
}

pub struct OpusDecoder {
    state: NonNull<ffi::OpusDecoder>,
    rate: u32,
}

// The state is an independent allocation used only through &mut self.
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    /// A mono decoder producing `rate` Hz audio, whatever bandwidth was sent.
    pub fn new(rate: u32) -> Result<Self> {
        let fs = check_rate(rate)?;
        let mut error = 0;
        // Returns an owned state, or null with `error` set.
        let state = unsafe { ffi::opus_decoder_create(fs, 1, &mut error) };
        let Some(state) = NonNull::new(state).filter(|_| error == ffi::OPUS_OK as c_int) else {
            bail!("creating Opus decoder: error {error}");
        };
        Ok(Self { state, rate })
    }

    /// Decodes one RTP payload (one Opus packet, up to 120 ms).
    pub fn decode(&mut self, payload: &[u8]) -> Option<Vec<i16>> {
        let len = i32::try_from(payload.len()).ok()?;
        let capacity = self.rate as usize * MAX_PACKET_MS / 1000;
        let mut pcm = vec![0i16; capacity];
        // `pcm` holds `capacity` mono samples, the most one packet can produce.
        let samples = unsafe {
            ffi::opus_decode(
                self.state.as_ptr(),
                payload.as_ptr(),
                len,
                pcm.as_mut_ptr(),
                capacity as c_int,
                0,
            )
        };
        pcm.truncate(usize::try_from(samples).ok()?);
        Some(pcm)
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        unsafe { ffi::opus_decoder_destroy(self.state.as_ptr()) }
    }
}
