// Writes tests/fixtures/svc_1280x720.ivf, a testsrc2 of three spatial layers a superframe.
//   ffmpeg -f lavfi -i testsrc2=size=1280x720:rate=30 -frames:v 3 -pix_fmt yuv420p -f rawvideo in.yuv
//   cc vp9_svc.c $(pkg-config --cflags --libs vpx) -o vp9_svc && ./vp9_svc in.yuv svc_1280x720.ivf
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <vpx/vp8cx.h>
#include <vpx/vpx_encoder.h>

enum { WIDTH = 1280, HEIGHT = 720, LAYERS = 3, FRAMES = 3, KBPS = 1500 };

static int failed(vpx_codec_ctx_t *codec, const char *what) {
    const char *detail = vpx_codec_error_detail(codec);
    fprintf(stderr, "%s, %s %s\n", what, vpx_codec_error(codec), detail ? detail : "");
    return 1;
}

static void put_le(uint8_t *at, uint64_t value, int bytes) {
    for (int i = 0; i < bytes; i++) at[i] = (uint8_t)(value >> (8 * i));
}

int main(int argc, char **argv) {
    if (argc != 3) return fprintf(stderr, "usage: vp9_svc <in.yuv> <out.ivf>\n"), 2;
    FILE *in = fopen(argv[1], "rb"), *out = fopen(argv[2], "wb");
    if (!in || !out) return perror("open"), 1;

    vpx_codec_enc_cfg_t cfg;
    if (vpx_codec_enc_config_default(vpx_codec_vp9_cx(), &cfg, 0)) return 1;
    cfg.g_w = WIDTH;
    cfg.g_h = HEIGHT;
    cfg.g_timebase = (vpx_rational_t){1, 30};
    cfg.g_threads = 1;
    cfg.g_lag_in_frames = 0;
    cfg.g_error_resilient = 1;
    cfg.g_pass = VPX_RC_ONE_PASS;
    cfg.rc_end_usage = VPX_CBR;
    cfg.rc_target_bitrate = KBPS;
    cfg.rc_dropframe_thresh = 0;
    cfg.rc_min_quantizer = 44;
    cfg.rc_max_quantizer = 60;
    cfg.kf_mode = VPX_KF_DISABLED;
    cfg.ss_number_layers = LAYERS;
    cfg.ts_number_layers = 1;
    cfg.ts_rate_decimator[0] = 1;
    cfg.temporal_layering_mode = VP9E_TEMPORAL_LAYERING_MODE_NOLAYERING;

    vpx_svc_extra_cfg_t svc;
    memset(&svc, 0, sizeof svc);
    for (int layer = 0; layer < LAYERS; layer++) {
        svc.max_quantizers[layer] = cfg.rc_max_quantizer;
        svc.min_quantizers[layer] = cfg.rc_min_quantizer;
        svc.scaling_factor_num[layer] = 1;
        svc.scaling_factor_den[layer] = 1 << (LAYERS - 1 - layer);
        svc.speed_per_layer[layer] = 7;
        cfg.ss_target_bitrate[layer] = cfg.layer_target_bitrate[layer] = KBPS << layer >> LAYERS;
    }
    cfg.rc_target_bitrate = 0;
    for (int layer = 0; layer < LAYERS; layer++)
        cfg.rc_target_bitrate += cfg.layer_target_bitrate[layer];

    vpx_codec_ctx_t codec;
    if (vpx_codec_enc_init(&codec, vpx_codec_vp9_cx(), &cfg, 0)) return failed(&codec, "init");
    if (vpx_codec_control(&codec, VP8E_SET_CPUUSED, 7)
        || vpx_codec_control(&codec, VP9E_SET_AQ_MODE, 0)
        || vpx_codec_control(&codec, VP9E_SET_SVC, 1)
        || vpx_codec_control(&codec, VP9E_SET_SVC_PARAMETERS, &svc))
        return failed(&codec, "control");

    uint8_t head[32] = "DKIF";
    put_le(head + 6, 32, 2);
    memcpy(head + 8, "VP90", 4);
    put_le(head + 12, WIDTH, 2);
    put_le(head + 14, HEIGHT, 2);
    put_le(head + 16, 30, 4);
    put_le(head + 20, 1, 4);
    put_le(head + 24, FRAMES, 4);
    fwrite(head, 1, sizeof head, out);

    static uint8_t pixels[WIDTH * HEIGHT * 3 / 2];
    vpx_image_t image;
    vpx_img_wrap(&image, VPX_IMG_FMT_I420, WIDTH, HEIGHT, 1, pixels);
    for (int frame = 0; frame < FRAMES; frame++) {
        if (fread(pixels, 1, sizeof pixels, in) != sizeof pixels) return perror("read"), 1;
        if (vpx_codec_encode(&codec, &image, frame, 1, 0, VPX_DL_REALTIME))
            return failed(&codec, "encode");
        vpx_codec_iter_t iter = NULL;
        for (const vpx_codec_cx_pkt_t *packet; (packet = vpx_codec_get_cx_data(&codec, &iter));) {
            if (packet->kind != VPX_CODEC_CX_FRAME_PKT) continue;
            uint8_t frame_head[12];
            put_le(frame_head, packet->data.frame.sz, 4);
            put_le(frame_head + 4, (uint64_t)packet->data.frame.pts, 8);
            fwrite(frame_head, 1, sizeof frame_head, out);
            fwrite(packet->data.frame.buf, 1, packet->data.frame.sz, out);
        }
    }
    vpx_codec_destroy(&codec);
    fclose(in);
    return fclose(out) ? 1 : 0;
}
