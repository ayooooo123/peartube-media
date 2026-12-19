/* Only this translation unit depends on FFmpeg struct layouts. Successful
 * receives move the software frame's buffer references into PtPicture. */
#include <errno.h>
#include <limits.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavutil/cpu.h>
#include <libavutil/imgutils.h>
#include <libavutil/pixdesc.h>

typedef struct {
    AVCodecContext *ctx;
    AVPacket *packet;
    AVFrame *frame;
} PtDecoder;

/* Matches Picture in ffmpeg.rs. lines are visible bytes, strides are signed. */
typedef struct {
    const char *format;
    int64_t pts;
    int width, height, lines[4], strides[4];
    const uint8_t *data[4];
    AVBufferRef *buffers[4];
    size_t rows[4], planes, retained;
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
    d->ctx->thread_count = 0;
    if (codec->id == AV_CODEC_ID_H264) {
        /* Frame threading adds one worker up to a ceiling of 16. Avoid
         * oversubscription on wide hosts; keep auto on small CPUs, where
         * the extra worker helps hide reference waits. */
        int cpus = av_cpu_count();
        if (cpus >= 8 && cpus < 16)
            d->ctx->thread_count = cpus;
    }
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
    *out = (PtPicture){0};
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
    size_t sizes[4];
    if ((err = av_image_fill_plane_sizes(sizes, f->format, f->height, lines)) < 0)
        return err;
    /* These software formats have at most four image buffers. A single
     * buffer may back several planes. Keep references, not the AVFrame's
     * side data, packet metadata or unrelated decoder state. */
    if (f->buf[4] || f->nb_extended_buf)
        return AVERROR_INVALIDDATA;
    for (int i = 0; i < 4; ++i) {
        if (f->buf[i]) {
            if (f->buf[i]->size > SIZE_MAX - out->retained)
                return AVERROR_INVALIDDATA;
            out->retained += f->buf[i]->size;
        }
        if (!sizes[i])
            continue;
        int width = out->lines[i], stride = f->linesize[i];
        if (i != (int)out->planes || !f->data[i] || width <= 0 || sizes[i] % width ||
            sizes[i] / width > (size_t)f->height || llabs((int64_t)stride) < width)
            return AVERROR_INVALIDDATA;
        size_t rows = sizes[i] / width;
        /* Bound both end rows inside the same referenced allocation, even
         * for a cropped picture with negative stride. Never slice padding. */
        AVBufferRef *buf = av_frame_get_plane_buffer(f, i);
        if (!buf || buf->size > PTRDIFF_MAX || buf->size < (size_t)width)
            return AVERROR_INVALIDDATA;
        uintptr_t start = (uintptr_t)f->data[i] - (uintptr_t)buf->data;
        int64_t delta = ((int64_t)rows - 1) * stride;
        if (start > buf->size - width ||
            (delta < 0 ? (uint64_t)-delta > start : (uint64_t)delta > buf->size - width - start))
            return AVERROR_INVALIDDATA;
        out->data[i] = f->data[i];
        out->strides[i] = stride;
        out->rows[i] = rows;
        out->planes++;
    }
    for (int i = 0; i < 4; ++i) {
        out->buffers[i] = f->buf[i];
        f->buf[i] = NULL;
    }
    av_frame_unref(f);
    return 0;
}

void pt_av_release(PtPicture *picture)
{
    for (int i = 0; i < 4; ++i)
        av_buffer_unref(&picture->buffers[i]);
}

void pt_av_reset(PtDecoder *d)
{
    av_frame_unref(d->frame);
    avcodec_flush_buffers(d->ctx);
}
