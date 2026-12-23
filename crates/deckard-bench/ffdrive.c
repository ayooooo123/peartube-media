/*
 * The FFmpeg side of the Deckard A/B (run.sh builds it once against stock
 * FFmpeg and once against Deckard's fork). Same modes and output as ptdrive:
 * a player's use of libavformat + libavcodec, software decode, automatic
 * threads, one `RESULT key=value ...` line.
 *
 *   ffdrive open   <url>             open + find_stream_info to the first frame
 *   ffdrive seek   <url> <seconds>   after the first frame: av_seek_frame
 *                                    (backward) + flush, then decode to the
 *                                    first frame at or after the target;
 *                                    packets before it go in with skip_frame
 *                                    NONREF, as Deckard's player seeks
 * ffdrive decode <url> <frames> rate and CPU over `frames` frames after
 * the 17-frame warm-up (16 frames hashed for MD5, then one unhashed frame)
 *
 * AV1 decodes with libdav1d (the native av1 decoder is hardware-only).
 * Frame MD5s hash the planes packed without padding, as FFmpeg's framemd5
 * and the player's headless capture do.
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <time.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/imgutils.h>
#include <libavutil/md5.h>

typedef struct Drive {
    AVFormatContext *fmt;
    AVCodecContext *dec;
    AVPacket *pkt;
    AVFrame *frame;
    int stream;
    int eof;
    int decoded;
} Drive;

static double now_ms(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1e3 + ts.tv_nsec / 1e6;
}

static double cpu_ms(void)
{
    struct rusage ru;
    getrusage(RUSAGE_SELF, &ru);
    return (ru.ru_utime.tv_sec + ru.ru_stime.tv_sec) * 1e3 +
           (ru.ru_utime.tv_usec + ru.ru_stime.tv_usec) / 1e3;
}

static void fail(const char *why)
{
    printf("RESULT error=%s\n", why);
    exit(1);
}

static void frame_md5(const AVFrame *f, char out[33])
{
    int size = av_image_get_buffer_size(f->format, f->width, f->height, 1);
    uint8_t *buf = av_malloc(size);
    uint8_t sum[16];
    if (!buf || av_image_copy_to_buffer(buf, size, (const uint8_t *const *)f->data, f->linesize,
                                        f->format, f->width, f->height, 1) < 0)
        fail("pack");
    av_md5_sum(sum, buf, size);
    av_free(buf);
    for (int i = 0; i < 16; i++)
        sprintf(out + 2 * i, "%02x", sum[i]);
}

static void drive_open(Drive *d, const char *url)
{
    memset(d, 0, sizeof(*d));
    if (avformat_open_input(&d->fmt, url, NULL, NULL) < 0)
        fail("open_input");
    if (avformat_find_stream_info(d->fmt, NULL) < 0)
        fail("find_stream_info");
    d->stream = av_find_best_stream(d->fmt, AVMEDIA_TYPE_VIDEO, -1, -1, NULL, 0);
    if (d->stream < 0)
        fail("no_video_stream");
    AVStream *st = d->fmt->streams[d->stream];
    const AVCodec *codec = st->codecpar->codec_id == AV_CODEC_ID_AV1
                               ? avcodec_find_decoder_by_name("libdav1d")
                               : avcodec_find_decoder(st->codecpar->codec_id);
    if (!codec)
        fail("no_decoder");
    d->dec = avcodec_alloc_context3(codec);
    if (!d->dec || avcodec_parameters_to_context(d->dec, st->codecpar) < 0)
        fail("decoder_params");
    d->dec->thread_count = 0;
    d->dec->pkt_timebase = st->time_base;
    if (avcodec_open2(d->dec, codec, NULL) < 0)
        fail("decoder_open");
    d->pkt = av_packet_alloc();
    d->frame = av_frame_alloc();
}

/* The next video frame at or after `target` (stream time base; AV_NOPTS_VALUE
 * for any), in d->frame. Frames before it are dropped; every frame the
 * decoder outputs counts in d->decoded. Returns 0, or <0 at the end. */
static int next_frame(Drive *d, int64_t target)
{
    for (;;) {
        av_frame_unref(d->frame);
        int ret = avcodec_receive_frame(d->dec, d->frame);
        if (ret == 0) {
            d->decoded++;
            if (target == AV_NOPTS_VALUE || d->frame->best_effort_timestamp >= target)
                return 0;
            continue;
        }
        if (ret != AVERROR(EAGAIN))
            return ret;
        ret = av_read_frame(d->fmt, d->pkt);
        if (ret < 0) {
            if (d->eof)
                return ret;
            d->eof = 1;
            d->dec->skip_frame = AVDISCARD_DEFAULT;
            avcodec_send_packet(d->dec, NULL);
            continue;
        }
        if (d->pkt->stream_index == d->stream) {
            if (target != AV_NOPTS_VALUE)
                d->dec->skip_frame = d->pkt->pts != AV_NOPTS_VALUE && d->pkt->pts < target
                                         ? AVDISCARD_NONREF : AVDISCARD_DEFAULT;
            ret = avcodec_send_packet(d->dec, d->pkt);
            if (ret < 0 && ret != AVERROR_INVALIDDATA)
                fail("send_packet");
        }
        av_packet_unref(d->pkt);
    }
}

static double frame_seconds(const Drive *d)
{
    return d->frame->best_effort_timestamp * av_q2d(d->fmt->streams[d->stream]->time_base);
}

int main(int argc, char **argv)
{
    av_log_set_level(AV_LOG_ERROR);
    if (argc < 3)
        fail("usage:_ffdrive_open|seek|decode_<url>_[seconds|frames]");
    const char *mode = argv[1], *url = argv[2];
    Drive d;
    char md5[33];

    if (!strcmp(mode, "open")) {
        double t0 = now_ms();
        drive_open(&d, url);
        if (next_frame(&d, AV_NOPTS_VALUE) < 0)
            fail("no_video_frame");
        double ms = now_ms() - t0;
        frame_md5(d.frame, md5);
        printf("RESULT ms=%.3f decoded=%d pts=%.6f md5=%s\n", ms, d.decoded, frame_seconds(&d), md5);
    } else if (!strcmp(mode, "seek") && argc > 3) {
        drive_open(&d, url);
        if (next_frame(&d, AV_NOPTS_VALUE) < 0)
            fail("no_video_frame");
        AVStream *st = d.fmt->streams[d.stream];
        int64_t target = llround(atof(argv[3]) / av_q2d(st->time_base));
        double t0 = now_ms();
        if (av_seek_frame(d.fmt, d.stream, target, AVSEEK_FLAG_BACKWARD) < 0)
            fail("seek");
        avcodec_flush_buffers(d.dec);
        d.eof = 0;
        d.decoded = 0;
        if (next_frame(&d, target) < 0)
            fail("no_frame_after_seek");
        double ms = now_ms() - t0;
        frame_md5(d.frame, md5);
        printf("RESULT ms=%.3f decoded=%d pts=%.6f md5=%s\n", ms, d.decoded, frame_seconds(&d), md5);
    } else if (!strcmp(mode, "decode") && argc > 3) {
        int want = atoi(argv[3]), frames = 0;
        char md5s[16 * 33 + 1] = "";
        drive_open(&d, url);
        for (int i = 0; i < 16; ++i) {
            if (next_frame(&d, AV_NOPTS_VALUE) < 0)
                fail("incomplete_warmup");
            frame_md5(d.frame, md5);
            if (i)
                strcat(md5s, ",");
            strcat(md5s, md5);
        }
        if (next_frame(&d, AV_NOPTS_VALUE) < 0)
            fail("incomplete_warmup");
        double t0 = now_ms(), c0 = cpu_ms();
        d.decoded = 0;
        while (frames < want) {
            if (next_frame(&d, AV_NOPTS_VALUE) < 0)
                fail("incomplete_decode");
            frames++;
        }
        double ms = now_ms() - t0, cpu = cpu_ms() - c0;
        printf("RESULT ms=%.3f fps=%.3f frames=%d decoded=%d cpu_ms=%.1f md5=%s\n",
               ms, frames * 1e3 / ms, frames, d.decoded, cpu, md5s);
    } else {
        fail("unknown_mode");
    }
    return 0;
}
