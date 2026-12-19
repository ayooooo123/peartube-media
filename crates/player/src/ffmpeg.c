/* Only this translation unit depends on FFmpeg struct layouts. A decoder owns
 * all FFmpeg references; no borrowed packet or plane outlives a call to Rust. */
#include <errno.h>
#include <limits.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavutil/imgutils.h>
#include <libavutil/pixdesc.h>

typedef struct {
    AVCodecContext *ctx;
    AVPacket *packet;
    AVFrame *frame;
} PtDecoder;

/* Matches Picture in ffmpeg.rs. sizes describe packed rows, not FFmpeg padding. */
typedef struct {
    const char *format;
    int64_t pts;
    int width, height, lines[4];
    size_t sizes[4];
    uint8_t range, primaries, transfer, matrix;
} PtPicture;

void pt_av_free(PtDecoder *d)
{
    av_frame_free(&d->frame);
    av_packet_free(&d->packet);
    avcodec_free_context(&d->ctx);
    av_free(d);
}

int pt_av_open(PtDecoder **out, const char *name, const uint8_t *extra, size_t len,
               int width, int height, int64_t max_pixels)
{
    if (len > INT_MAX - AV_INPUT_BUFFER_PADDING_SIZE)
        return AVERROR(EINVAL);
    const AVCodec *codec = avcodec_find_decoder_by_name(name);
    if (!codec)
        return AVERROR_DECODER_NOT_FOUND;
    PtDecoder *d = av_mallocz(sizeof(*d));
    if (!d)
        return AVERROR(ENOMEM);
    int err = AVERROR(ENOMEM);
    d->ctx = avcodec_alloc_context3(codec);
    d->packet = av_packet_alloc();
    d->frame = av_frame_alloc();
    if (!d->ctx || !d->packet || !d->frame)
        goto fail;
    d->ctx->width = width;
    d->ctx->height = height;
    d->ctx->max_pixels = max_pixels;
    /* Native frame scheduling, like ffmpeg -threads auto. */
    d->ctx->thread_count = 0;
    if (len) {
        d->ctx->extradata = av_mallocz(len + AV_INPUT_BUFFER_PADDING_SIZE);
        if (!d->ctx->extradata)
            goto fail;
        memcpy(d->ctx->extradata, extra, len);
        d->ctx->extradata_size = (int)len;
    } else if (codec->id == AV_CODEC_ID_H264) {
        /* The player sends Annex B parameter sets in their own packet. */
        d->ctx->flags2 |= AV_CODEC_FLAG2_CHUNKS;
    }
    err = avcodec_open2(d->ctx, codec, NULL);
    if (err < 0)
        goto fail;
    *out = d;
    return 0;
fail:
    pt_av_free(d);
    return err;
}

int pt_av_send(PtDecoder *d, const uint8_t *data, size_t len, int64_t pts,
               int64_t dts, int64_t duration, int key, int corrupt, int discard)
{
    if (!data)
        return avcodec_send_packet(d->ctx, NULL);
    if (!len || len > INT_MAX - AV_INPUT_BUFFER_PADDING_SIZE)
        return AVERROR(EINVAL);
    AVPacket *p = d->packet;
    int err = av_new_packet(p, (int)len);
    if (err < 0)
        return err;
    /* Rust packets need not have the trailing zero padding required by libavcodec. */
    memcpy(p->data, data, len);
    p->pts = pts;
    p->dts = dts;
    p->duration = duration;
    p->flags = (key ? AV_PKT_FLAG_KEY : 0) | (corrupt ? AV_PKT_FLAG_CORRUPT : 0) |
               (discard ? AV_PKT_FLAG_DISCARD : 0);
    err = avcodec_send_packet(d->ctx, p);
    av_packet_unref(p);
    return err;
}

int pt_av_receive(PtDecoder *d, PtPicture *out)
{
    AVFrame *f = d->frame;
    int err = avcodec_receive_frame(d->ctx, f);
    if (err == AVERROR(EAGAIN)) return 1;
    if (err == AVERROR_EOF) return 2;
    if (err < 0) return err;
    out->format = av_get_pix_fmt_name(f->format);
    out->pts = f->best_effort_timestamp;
    out->width = f->width;
    out->height = f->height;
    out->range = f->color_range;
    out->primaries = f->color_primaries;
    out->transfer = f->color_trc;
    out->matrix = f->colorspace;
    if (!out->format || f->width <= 0 || f->height <= 0 || f->width > 16384 || f->height > 16384)
        return AVERROR_INVALIDDATA;
    if ((err = av_image_fill_linesizes(out->lines, f->format, f->width)) < 0)
        return err;
    ptrdiff_t lines[4];
    for (int i = 0; i < 4; ++i)
        lines[i] = out->lines[i];
    return av_image_fill_plane_sizes(out->sizes, f->format, f->height, lines);
}

int pt_av_copy(PtDecoder *d, int plane, uint8_t *dst, int stride, size_t len)
{
    AVFrame *f = d->frame;
    if (plane < 0 || plane >= 4 || !f->data[plane] || stride <= 0 || len % stride ||
        len / stride > (size_t)f->height || llabs((int64_t)f->linesize[plane]) < stride)
        return AVERROR_INVALIDDATA;
    av_image_copy_plane(dst, stride, f->data[plane], f->linesize[plane], stride, (int)(len / stride));
    return 0;
}

void pt_av_reset(PtDecoder *d)
{
    av_frame_unref(d->frame);
    avcodec_flush_buffers(d->ctx);
}
