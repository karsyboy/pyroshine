// The shim uses public FFmpeg types from the build headers and opens only the
// matching runtime SONAMEs. Rust owns one opaque encoder per audio epoch.
#include <dlfcn.h>
#include <pthread.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavutil/frame.h>
#include <libavutil/log.h>
#include <libavutil/version.h>

#define STRINGIFY_INNER(value) #value
#define STRINGIFY(value) STRINGIFY_INNER(value)

#define CODEC_FUNCTIONS(X)          \
    X(avcodec_find_encoder_by_name) \
    X(avcodec_alloc_context3)       \
    X(avcodec_free_context)         \
    X(avcodec_open2)                \
    X(avcodec_send_frame)           \
    X(avcodec_receive_packet)       \
    X(av_packet_alloc)              \
    X(av_packet_free)               \
    X(av_packet_unref)

#define UTIL_FUNCTIONS(X)        \
    X(av_frame_alloc)            \
    X(av_frame_free)             \
    X(av_frame_get_buffer)       \
    X(av_frame_make_writable)    \
    X(av_log_set_level)

#define DECLARE(name) __typeof__(&name) name;
static struct {
    CODEC_FUNCTIONS(DECLARE)
    UTIL_FUNCTIONS(DECLARE)
    int ready;
} api;
#undef DECLARE

static const char codec_library[] = "libavcodec.so." STRINGIFY(LIBAVCODEC_VERSION_MAJOR);

static void load_ffmpeg(void) {
    void *codec = dlopen(codec_library, RTLD_NOW | RTLD_LOCAL);
    void *util = dlopen("libavutil.so." STRINGIFY(LIBAVUTIL_VERSION_MAJOR), RTLD_NOW | RTLD_LOCAL);
    if (!codec || !util)
        goto unavailable;

#define LOAD_CODEC(name) if (!(api.name = dlsym(codec, #name))) goto unavailable;
#define LOAD_UTIL(name) if (!(api.name = dlsym(util, #name))) goto unavailable;
    CODEC_FUNCTIONS(LOAD_CODEC)
    UTIL_FUNCTIONS(LOAD_UTIL)
#undef LOAD_CODEC
#undef LOAD_UTIL

    // FFmpeg writes to stderr itself, and warns at every close of an encoder.
    api.av_log_set_level(AV_LOG_ERROR);
    // The function pointers stay valid for the life of the process.
    api.ready = 1;
    return;

unavailable:
    if (codec)
        dlclose(codec);
    if (util)
        dlclose(util);
}

static const AVCodec *find_encoder(const char *name) {
    static pthread_once_t once = PTHREAD_ONCE_INIT;
    pthread_once(&once, load_ffmpeg);
    return api.ready ? api.avcodec_find_encoder_by_name(name) : NULL;
}

const char *moonshine_dolby_library(void) {
    return codec_library;
}

int moonshine_dolby_available(const char *name) {
    return find_encoder(name) != NULL;
}

struct moonshine_dolby {
    AVCodecContext *context;
    AVFrame *frame;
    AVPacket *packet;
};

void moonshine_dolby_free(struct moonshine_dolby *encoder) {
    api.av_packet_free(&encoder->packet);
    api.av_frame_free(&encoder->frame);
    api.avcodec_free_context(&encoder->context);
    free(encoder);
}

int moonshine_dolby_open(const char *name, int channels, int bitrate,
                        struct moonshine_dolby **out) {
    const AVCodec *codec = find_encoder(name);
    if (!codec)
        return AVERROR_ENCODER_NOT_FOUND;
    if (channels != 2 && channels != 6)
        return AVERROR(EINVAL);

    struct moonshine_dolby *encoder = calloc(1, sizeof(*encoder));
    if (!encoder)
        return AVERROR(ENOMEM);

    int result = AVERROR(ENOMEM);
    encoder->context = api.avcodec_alloc_context3(codec);
    encoder->frame = api.av_frame_alloc();
    encoder->packet = api.av_packet_alloc();
    if (!encoder->context || !encoder->frame || !encoder->packet)
        goto fail;

    AVCodecContext *context = encoder->context;
    context->sample_rate = 48000;
    context->time_base = (AVRational){1, context->sample_rate};
    context->sample_fmt = AV_SAMPLE_FMT_FLTP;
    // The Pulse sink supplies FL, FR, FC, LFE, rear left, rear right.
    context->ch_layout = channels == 6 ? (AVChannelLayout) AV_CHANNEL_LAYOUT_5POINT1_BACK
                                      : (AVChannelLayout) AV_CHANNEL_LAYOUT_STEREO;
    context->bit_rate = bitrate;

    result = api.avcodec_open2(context, codec, NULL);
    if (result < 0)
        goto fail;
    if (context->frame_size != 1536) {
        result = AVERROR_INVALIDDATA;
        goto fail;
    }

    AVFrame *frame = encoder->frame;
    frame->format = context->sample_fmt;
    frame->sample_rate = context->sample_rate;
    // Both layouts are native masks and own no resources.
    frame->ch_layout = context->ch_layout;
    frame->nb_samples = context->frame_size;
    result = api.av_frame_get_buffer(frame, 0);
    if (result < 0)
        goto fail;

    *out = encoder;
    return 0;

fail:
    moonshine_dolby_free(encoder);
    return result;
}

int moonshine_dolby_encode(struct moonshine_dolby *encoder, const float *samples,
                          int64_t pts, uint8_t *payload, size_t capacity) {
    AVFrame *frame = encoder->frame;
    AVPacket *packet = encoder->packet;
    int result = api.av_frame_make_writable(frame);
    if (result < 0)
        return result;

    int channels = frame->ch_layout.nb_channels;
    for (int channel = 0; channel < channels; ++channel) {
        float *plane = (float *)frame->data[channel];
        for (int i = 0; i < frame->nb_samples; ++i)
            plane[i] = samples[i * channels + channel];
    }
    frame->pts = pts;
    result = api.avcodec_send_frame(encoder->context, frame);
    if (result < 0)
        return result;
    result = api.avcodec_receive_packet(encoder->context, packet);
    if (result < 0)
        return result;

    // Fixed-size syncframes are required by the client's audio FEC queue.
    result = AVERROR_INVALIDDATA;
    if (packet->size > 0 && (size_t)packet->size == capacity) {
        memcpy(payload, packet->data, capacity);
        result = packet->size;
    }
    api.av_packet_unref(packet);
    return result;
}
