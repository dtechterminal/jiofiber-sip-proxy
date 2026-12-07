#ifndef EVS_SHIM_H
#define EVS_SHIM_H
struct evs_encoder;
struct evs_decoder;
/* max_band: 0 NB, 1 WB, 2 SWB, 3 FB (clamped to the input rate). */
struct evs_encoder *evs_encoder_new(int input_fs, int bitrate, int max_band);
/* Encodes input_fs/50 samples; writes the packed frame to out (>= 320 bytes); returns bits. */
int evs_encode(struct evs_encoder *e, const short *pcm, unsigned char *out);
void evs_encoder_free(struct evs_encoder *e);
struct evs_decoder *evs_decoder_new(int output_fs);
/* Decodes one RTP payload; returns samples written (frames * output_fs/50), or -1. */
int evs_decode(struct evs_decoder *d, const unsigned char *payload, int len, int hf_only,
               short *pcm, int max_frames);
void evs_decoder_free(struct evs_decoder *d);
#endif
