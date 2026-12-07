/* Frame-at-a-time wrapper around the 3GPP EVS floating-point reference code (TS 26.443),
 * for RTP use: encode 20 ms of PCM into one EVS primary frame, and decode one RTP payload
 * (compact or header-full format, TS 26.445 Annex A) into PCM. Mirrors the per-frame steps
 * of the reference encoder.c main loop and the EVS_RX decoder in EvsRXlib.c. */
#include <stdlib.h>
#include <string.h>
#include "options.h"
#include "cnst.h"
#include "prot.h"
#include "rom_com.h"
#include "evs_rtp_payload.h"
#include "shim.h"

/* Frame counter the reference code expects from its main programs. */
long frame = 0;

struct evs_encoder {
    Encoder_State st;
    Indice indices[MAX_NUM_INDICES];
};

struct evs_decoder {
    Decoder_State st;
};

static short codec_mode_for(long brate)
{
    switch (brate) {
    case 9600: case 16400: case 24400: case 48000: case 96000: case 128000:
        return MODE2;
    default:
        return MODE1;
    }
}

struct evs_encoder *evs_encoder_new(int input_fs, int bitrate, int max_band)
{
    struct evs_encoder *e = calloc(1, sizeof *e);
    Encoder_State *st;
    if (!e) return NULL;
    st = &e->st;
    st->input_Fs = input_fs;
    st->total_brate = bitrate;
    st->Opt_AMR_WB = 0;
    st->Opt_DTX_ON = 0;
    st->Opt_RF_ON = 0;
    st->rf_fec_offset = 0;
    st->rf_fec_indicator = 1;
    st->max_bwidth = (short)max_band;
    st->interval_SID = FIXED_SID_RATE;
    st->var_SID_rate_flag = 1;
    st->Opt_SC_VBR = 0;
    st->last_Opt_SC_VBR = 0;
    st->bitstreamformat = MIME;
    if (input_fs == 8000 && st->max_bwidth > NB) st->max_bwidth = NB;
    else if (input_fs == 16000 && st->max_bwidth > WB) st->max_bwidth = WB;
    else if (input_fs == 32000 && st->max_bwidth > SWB) st->max_bwidth = SWB;
    if ((input_fs == 8000 || st->max_bwidth == NB) && st->total_brate > ACELP_24k40)
        st->total_brate = ACELP_24k40;
    st->codec_mode = codec_mode_for(st->total_brate);
    st->last_codec_mode = st->codec_mode;
    st->ind_list = e->indices;
    init_encoder(st);
    return e;
}

int evs_encode(struct evs_encoder *e, const short *pcm, unsigned char *out)
{
    Encoder_State *st = &e->st;
    Word16 bits = 0;
    /* Channel-aware mode is never used: the same reset the reference main loop applies. */
    if (st->total_brate == ACELP_13k20) {
        st->codec_mode = MODE1;
        reset_rf_indices(st);
    }
    st->Opt_RF_ON = 0;
    st->rf_fec_offset = 0;
    evs_enc(st, pcm, (short)(st->input_Fs / 50));
    indices_to_serial(st, out, &bits);
    reset_indices_enc(st);
    frame++;
    return bits;
}

void evs_encoder_free(struct evs_encoder *e)
{
    if (!e) return;
    destroy_encoder(&e->st);
    free(e);
}

struct evs_decoder *evs_decoder_new(int output_fs)
{
    struct evs_decoder *d = calloc(1, sizeof *d);
    Decoder_State *st;
    if (!d) return NULL;
    st = &d->st;
    st->cldfbAna = st->cldfbBPF = st->cldfbSyn = NULL;
    st->hFdCngDec = NULL;
    st->writeFECoffset = 0;
    st->codec_mode = 0; /* set from the first frame */
    st->Opt_AMR_WB = 0;
    st->Opt_VOIP = 1;
    st->bitstreamformat = VOIP_RTPDUMP;
    st->sdp_hf_only = 0;
    st->output_Fs = output_fs;
    return d;
}

static void decode_frame(Decoder_State *st, unsigned char *bits, int nbits, bool amrwb_io,
                         uint16_t frame_type, bool q, short *pcm)
{
    float output[L_FRAME48k];
    if (st->codec_mode == 0) {
        /* First frame: initialise, then parse it (init_decoder overwrites total_brate). */
        st->ini_frame = 0;
        st->prev_use_partial_copy = 0;
        init_decoder(st);
    }
    read_indices_from_djb(st, bits, nbits, amrwb_io, frame_type, q, 0, 0);
    if (st->codec_mode == MODE1) {
        if (st->Opt_AMR_WB) amr_wb_dec(st, output);
        else evs_dec(st, output, FRAMEMODE_NORMAL);
    } else if (st->bfi == 0) {
        evs_dec(st, output, FRAMEMODE_NORMAL);
    } else {
        evs_dec(st, output, FRAMEMODE_MISSING);
    }
    syn_output(output, (short)(st->output_Fs / 50), pcm);
    if (st->ini_frame < MAX_FRAME_COUNTER) st->ini_frame++;
}

int evs_decode(struct evs_decoder *d, const unsigned char *payload, int len, int hf_only,
               short *pcm, int max_frames)
{
    Decoder_State *st = &d->st;
    int frames = 0, index = 0;
    int samples = st->output_Fs / 50;
    bool following = true;
    if (len <= 0 || len > 0xffff) return -1;
    for (; following && frames < max_frames; index++) {
        bool amrwb_io = false, q = true;
        uint16_t frame_type = 0, nbits = 0;
        unsigned char *bits = NULL;
        if (!evsPayload_unpackFrame(hf_only != 0, (const char *)payload, (uint16_t)len,
                                    (uint16_t)index, &amrwb_io, &following, &frame_type, &q,
                                    &bits, &nbits))
            return frames ? frames * samples : -1;
        /* NO_DATA and SPEECH_LOST frames carry nothing to decode. */
        if (nbits == 0 && frame_type >= 14) continue;
        decode_frame(st, bits, nbits, amrwb_io, frame_type, q, pcm + frames * samples);
        frames++;
    }
    return frames * samples;
}

void evs_decoder_free(struct evs_decoder *d)
{
    if (!d) return;
    if (d->st.codec_mode != 0) destroy_decoder(&d->st);
    free(d);
}
