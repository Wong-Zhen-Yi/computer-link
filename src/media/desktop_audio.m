// ScreenCaptureKit delivers native float PCM; we convert directly to clamped
// S16LE so GStreamer's audioconvert and audioresample stay in passthrough.
// This adapter owns its appsrc reference until the last queued audio callback
// has finished.
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreMedia/CoreMedia.h>
#import <AudioToolbox/AudioToolbox.h>
#include <gst/app/gstappsrc.h>
#include <stdint.h>

static inline int16_t cl_float_to_s16(float sample) {
    if (sample >= 1.0f) return 32767;
    if (sample <= -1.0f) return -32768;
    return (int16_t)(sample * 32767.0f);
}

API_AVAILABLE(macos(13.0))
@interface CLAudioOutput : NSObject <SCStreamOutput, SCStreamDelegate>
@property(nonatomic, assign) GstAppSrc *source;
@end

@implementation CLAudioOutput
- (void)dealloc {
    if (_source) gst_object_unref(_source);
}
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    gst_app_src_end_of_stream(_source);
}
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeAudio || !CMSampleBufferDataIsReady(sample)) return;
    const AudioStreamBasicDescription *asbd =
        CMAudioFormatDescriptionGetStreamBasicDescription(CMSampleBufferGetFormatDescription(sample));
    if (!asbd || asbd->mFormatID != kAudioFormatLinearPCM ||
        !(asbd->mFormatFlags & kAudioFormatFlagIsFloat) || asbd->mBitsPerChannel != 32 ||
        asbd->mChannelsPerFrame != 2 || asbd->mSampleRate != 48000) return;
    CMItemCount frames = CMSampleBufferGetNumSamples(sample);
    if (frames < 1 || frames > 48000) return;
    struct { AudioBufferList list; AudioBuffer second; } audio = {0};
    CMBlockBufferRef block = NULL;
    if (CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(sample, NULL, &audio.list,
        sizeof(audio), NULL, NULL, kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, &block)) return;
    const AudioBuffer *planes = audio.list.mBuffers;
    size_t plane_bytes = frames * sizeof(float);
    size_t out_bytes = frames * 2 * sizeof(int16_t);
    GstBuffer *buffer = NULL;
    if (audio.list.mNumberBuffers == 2 && planes[0].mDataByteSize >= plane_bytes &&
        planes[1].mDataByteSize >= plane_bytes && planes[0].mData && planes[1].mData) {
        const float *left = planes[0].mData, *right = planes[1].mData;
        int16_t *stereo = g_malloc(out_bytes);
        for (CMItemCount i = 0; i < frames; i++) {
            stereo[2 * i] = cl_float_to_s16(left[i]);
            stereo[2 * i + 1] = cl_float_to_s16(right[i]);
        }
        buffer = gst_buffer_new_wrapped(stereo, out_bytes);
    } else if (audio.list.mNumberBuffers == 1 && planes[0].mDataByteSize >= 2 * plane_bytes && planes[0].mData) {
        const float *src = planes[0].mData;
        int16_t *stereo = g_malloc(out_bytes);
        CMItemCount samples = frames * 2;
        for (CMItemCount i = 0; i < samples; i++) {
            stereo[i] = cl_float_to_s16(src[i]);
        }
        buffer = gst_buffer_new_wrapped(stereo, out_bytes);
    }
    if (block) CFRelease(block);
    if (buffer) {
        GST_BUFFER_DURATION(buffer) = gst_util_uint64_scale(frames, GST_SECOND, 48000);
        gst_app_src_push_buffer(_source, buffer);
    }
}
@end

API_AVAILABLE(macos(13.0))
@interface CLAudioCapture : NSObject
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, strong) CLAudioOutput *output;
@end
@implementation CLAudioCapture
@end

bool cl_audio_supported(void) {
    if (@available(macOS 13.0, *)) return true;
    return false;
}

void *cl_audio_start(GstAppSrc *source) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            dispatch_semaphore_t ready = dispatch_semaphore_create(0);
            __block SCDisplay *display = nil;
            [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:YES
                completionHandler:^(SCShareableContent *content, NSError *error) {
                    (void)error;
                    display = content.displays.firstObject;
                    dispatch_semaphore_signal(ready);
                }];
            if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)) || !display)
                return NULL;
            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
            SCStreamConfiguration *config = [SCStreamConfiguration new];
            config.width = 16;
            config.height = 16;
            // Minimize background video cadence: we only attach an audio output,
            // and leaving minimumFrameInterval unset makes WindowServer capture
            // and downscale the display at 60 fps alongside avfvideosrc.
            config.minimumFrameInterval = CMTimeMake(1, 1);
            config.showsCursor = NO;
            config.queueDepth = 1;
            config.capturesAudio = YES;
            config.excludesCurrentProcessAudio = YES;
            config.sampleRate = 48000;
            config.channelCount = 2;
            CLAudioCapture *owner = [CLAudioCapture new];
            CLAudioOutput *output = [CLAudioOutput new];
            output.source = gst_object_ref(source);
            owner.output = output;
            owner.stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:output];
            dispatch_queue_t queue = dispatch_queue_create("computer-link.audio", DISPATCH_QUEUE_SERIAL);
            if (![owner.stream addStreamOutput:output type:SCStreamOutputTypeAudio sampleHandlerQueue:queue error:NULL])
                return NULL;
            [owner.stream startCaptureWithCompletionHandler:^(NSError *error) {
                if (error) gst_app_src_end_of_stream(output.source);
            }];
            return (__bridge_retained void *)owner;
        }
        return NULL;
    }
}

void cl_audio_stop(void *capture) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            CLAudioCapture *owner = (__bridge_transfer CLAudioCapture *)capture;
            [owner.stream stopCaptureWithCompletionHandler:^(NSError *error) {
                (void)error;
                [owner.stream removeStreamOutput:owner.output type:SCStreamOutputTypeAudio error:NULL];
            }];
        }
    }
}
