//! EVS (3GPP TS 26.441), from the 3GPP floating-point reference code built in by `build.rs`
//! and wrapped frame-at-a-time by `evs/shim.c`. The PCM side runs at 16 kHz, or at 48 kHz
//! when the other leg is Opus, so super-wideband audio passes through.

use std::{
    ffi::{c_int, c_short, c_uchar, c_void},
    ptr::NonNull,
};

use anyhow::{Context, Result};

unsafe extern "C" {
    fn evs_encoder_new(input_fs: c_int, bitrate: c_int, max_band: c_int) -> *mut c_void;
    fn evs_encode(encoder: *mut c_void, pcm: *const c_short, out: *mut c_uchar) -> c_int;
    fn evs_encoder_free(encoder: *mut c_void);
    fn evs_decoder_new(output_fs: c_int) -> *mut c_void;
    fn evs_decode(
        decoder: *mut c_void,
        payload: *const c_uchar,
        len: c_int,
        hf_only: c_int,
        pcm: *mut c_short,
        max_frames: c_int,
    ) -> c_int;
    fn evs_decoder_free(decoder: *mut c_void);
}

/// EVS primary bit rates by frame type index (TS 26.445 Table A.4); index 12 is SID.
pub const PRIMARY_RATES: [u32; 12] = [
    2_800, 7_200, 8_000, 9_600, 13_200, 16_400, 24_400, 32_000, 48_000, 64_000, 96_000, 128_000,
];
/// Most frames one RTP payload may carry that we decode.
const MAX_FRAMES: usize = 8;

/// Audio bandwidth the EVS encoder may use, as numbered by the reference code. The
/// encoder also stays within what its input rate holds (wideband at 16 kHz).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Band {
    Narrow = 0,
    Wide = 1,
    SuperWide = 2,
}

fn check_rate(pcm_rate: u32) -> Result<c_int> {
    anyhow::ensure!(
        matches!(pcm_rate, 16_000 | 48_000),
        "unsupported EVS PCM rate {pcm_rate}"
    );
    Ok(pcm_rate as c_int)
}

pub struct EvsEncoder {
    state: NonNull<c_void>,
    rate: u32,
    samples: usize,
    header_full: bool,
}

// The state is an independent allocation used only through &mut self.
unsafe impl Send for EvsEncoder {}

impl EvsEncoder {
    /// `rate` must be one of `PRIMARY_RATES` from 7.2 kbit/s up. `header_full` sends the
    /// header-full payload format (required when the receiver asked for `hf-only=1`).
    /// Input is 20 ms frames of `pcm_rate` audio (16 or 48 kHz).
    pub fn new(rate: u32, band: Band, header_full: bool, pcm_rate: u32) -> Result<Self> {
        anyhow::ensure!(
            PRIMARY_RATES[1..].contains(&rate),
            "unsupported EVS rate {rate}"
        );
        let rate_arg = c_int::try_from(rate)?;
        let input_fs = check_rate(pcm_rate)?;
        // Returns an owned state, or null on allocation failure.
        let state = unsafe { evs_encoder_new(input_fs, rate_arg, band as c_int) };
        let state = NonNull::new(state).context("creating EVS encoder")?;
        Ok(Self {
            state,
            rate,
            samples: pcm_rate as usize / 50,
            header_full,
        })
    }

    /// Encodes 20 ms of audio into one RTP payload.
    pub fn encode(&mut self, pcm: &[i16]) -> Vec<u8> {
        assert_eq!(pcm.len(), self.samples);
        let mut frame = [0u8; 400];
        // At most 128 kbit/s: 2560 bits = 320 bytes per frame.
        let bits = unsafe { evs_encode(self.state.as_ptr(), pcm.as_ptr(), frame.as_mut_ptr()) };
        let bytes = usize::try_from(bits).unwrap_or(0).div_ceil(8).min(320);
        let mut payload = Vec::with_capacity(bytes + 1);
        if self.header_full {
            // ToC: H=0, F=0, EVS mode, frame type index of the bit rate.
            let index = PRIMARY_RATES.iter().position(|&rate| rate == self.rate);
            payload.push(index.unwrap_or(0) as u8 & 0x0f);
        }
        payload.extend_from_slice(&frame[..bytes]);
        payload
    }
}

impl Drop for EvsEncoder {
    fn drop(&mut self) {
        unsafe { evs_encoder_free(self.state.as_ptr()) }
    }
}

pub struct EvsDecoder {
    state: NonNull<c_void>,
    samples: usize,
    header_full: bool,
}

// The state is an independent allocation used only through &mut self.
unsafe impl Send for EvsDecoder {}

impl EvsDecoder {
    /// `header_full` is true when the sender declared `hf-only=1`. Output is `pcm_rate`
    /// audio (16 or 48 kHz).
    pub fn new(header_full: bool, pcm_rate: u32) -> Result<Self> {
        let output_fs = check_rate(pcm_rate)?;
        let state = unsafe { evs_decoder_new(output_fs) };
        let state = NonNull::new(state).context("creating EVS decoder")?;
        Ok(Self {
            state,
            samples: pcm_rate as usize / 50,
            header_full,
        })
    }

    /// Decodes one RTP payload (compact or header-full).
    pub fn decode(&mut self, payload: &[u8]) -> Option<Vec<i16>> {
        let len = c_int::try_from(payload.len()).ok()?;
        let mut pcm = vec![0i16; MAX_FRAMES * self.samples];
        // The shim writes at most MAX_FRAMES frames of `samples` each.
        let samples = unsafe {
            evs_decode(
                self.state.as_ptr(),
                payload.as_ptr(),
                len,
                c_int::from(self.header_full),
                pcm.as_mut_ptr(),
                MAX_FRAMES as c_int,
            )
        };
        let samples = usize::try_from(samples).ok()?;
        pcm.truncate(samples);
        Some(pcm)
    }
}

impl Drop for EvsDecoder {
    fn drop(&mut self) {
        unsafe { evs_decoder_free(self.state.as_ptr()) }
    }
}
