// H.264 software decoder for Linux, on top of FFmpeg's libavcodec and libswscale.
//
// OpenH264 cannot decode iPhone screen mirroring for long: the iPhone encoder
// uses long-term reference frames, and OpenH264 leaks a picture buffer each
// time one is marked, until decoding fails and the picture freezes. libavcodec
// handles the full High profile. This file keeps FFmpeg's structs on the C
// side, so the Rust code only sees a few functions and does not depend on the
// FFmpeg version's struct layout.

#include "h264_decoder.h"

#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavutil/imgutils.h>
#include <libavutil/pixdesc.h>
#include <libswscale/swscale.h>

struct blk_h264 {
    AVCodecContext *ctx;
    AVPacket *packet;
    AVFrame *frame;
    struct SwsContext *sws;
    int sws_w, sws_h, sws_fmt, sws_range, sws_space;
    uint8_t *rgba;
    size_t rgba_size;
    int width, height;
};

blk_h264 *blk_h264_new(void) {
    const AVCodec *codec = avcodec_find_decoder(AV_CODEC_ID_H264);
    if (!codec) return NULL;
    blk_h264 *d = calloc(1, sizeof(*d));
    if (!d) return NULL;
    d->ctx = avcodec_alloc_context3(codec);
    d->packet = av_packet_alloc();
    d->frame = av_frame_alloc();
    if (!d->ctx || !d->packet || !d->frame) {
        blk_h264_free(d);
        return NULL;
    }
    // Show every frame as soon as it is decoded. Frame threading would hold
    // back one frame per thread, so only slice threading is allowed.
    d->ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    d->ctx->thread_type = FF_THREAD_SLICE;
    d->ctx->thread_count = 0;
    if (avcodec_open2(d->ctx, codec, NULL) < 0) {
        blk_h264_free(d);
        return NULL;
    }
    d->sws_fmt = -1;
    return d;
}

void blk_h264_free(blk_h264 *d) {
    if (!d) return;
    sws_freeContext(d->sws);
    av_frame_free(&d->frame);
    av_packet_free(&d->packet);
    avcodec_free_context(&d->ctx);
    free(d->rgba);
    free(d);
}

int blk_h264_send(blk_h264 *d, const uint8_t *data, size_t len) {
    if (len > INT32_MAX) return AVERROR(EINVAL);
    av_packet_unref(d->packet);
    int err = av_new_packet(d->packet, (int)len);
    if (err < 0) return err;
    memcpy(d->packet->data, data, len);
    err = avcodec_send_packet(d->ctx, d->packet);
    av_packet_unref(d->packet);
    return err;
}

static int sws_colorspace(enum AVColorSpace space, int height) {
    switch (space) {
    case AVCOL_SPC_BT709: return SWS_CS_ITU709;
    case AVCOL_SPC_BT2020_NCL:
    case AVCOL_SPC_BT2020_CL: return SWS_CS_BT2020;
    case AVCOL_SPC_SMPTE170M:
    case AVCOL_SPC_BT470BG: return SWS_CS_ITU601;
    default: return height >= 720 ? SWS_CS_ITU709 : SWS_CS_ITU601;
    }
}

static int convert(blk_h264 *d) {
    AVFrame *f = d->frame;
    int full = f->color_range == AVCOL_RANGE_JPEG || f->format == AV_PIX_FMT_YUVJ420P;
    int space = sws_colorspace(f->colorspace, f->height);
    if (!d->sws || d->sws_w != f->width || d->sws_h != f->height || d->sws_fmt != f->format ||
        d->sws_range != full || d->sws_space != space) {
        sws_freeContext(d->sws);
        d->sws = sws_getContext(f->width, f->height, f->format, f->width, f->height, AV_PIX_FMT_RGBA,
                                SWS_BILINEAR, NULL, NULL, NULL);
        if (!d->sws) return AVERROR(ENOMEM);
        const int *coefs = sws_getCoefficients(space);
        sws_setColorspaceDetails(d->sws, coefs, full, sws_getCoefficients(SWS_CS_DEFAULT), 1, 0, 1 << 16,
                                 1 << 16);
        d->sws_w = f->width;
        d->sws_h = f->height;
        d->sws_fmt = f->format;
        d->sws_range = full;
        d->sws_space = space;
    }
    size_t need = (size_t)f->width * f->height * 4;
    if (d->rgba_size < need) {
        free(d->rgba);
        d->rgba = malloc(need);
        d->rgba_size = d->rgba ? need : 0;
        if (!d->rgba) return AVERROR(ENOMEM);
    }
    uint8_t *dst[4] = {d->rgba, NULL, NULL, NULL};
    int dst_stride[4] = {f->width * 4, 0, 0, 0};
    sws_scale(d->sws, (const uint8_t *const *)f->data, f->linesize, 0, f->height, dst, dst_stride);
    return 0;
}

int blk_h264_receive(blk_h264 *d, int want_rgba) {
    av_frame_unref(d->frame);
    int err = avcodec_receive_frame(d->ctx, d->frame);
    if (err == AVERROR(EAGAIN) || err == AVERROR_EOF) return 0;
    if (err < 0) return err;
    d->width = d->frame->width;
    d->height = d->frame->height;
    if (want_rgba) {
        err = convert(d);
        if (err < 0) return err;
        return 2;
    }
    return 1;
}

const uint8_t *blk_h264_rgba(const blk_h264 *d, int *width, int *height) {
    *width = d->width;
    *height = d->height;
    return d->rgba;
}

void blk_h264_error(int code, char *buf, size_t len) {
    av_strerror(code, buf, len);
}
