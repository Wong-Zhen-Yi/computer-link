// ScreenCaptureKit delivers native float PCM. This adapter owns its appsrc
// reference until the last queued audio callback has finished.
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreMedia/CoreMedia.h>
#import <AudioToolbox/AudioToolbox.h>
#include <gst/app/gstappsrc.h>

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
    size_t size = frames * sizeof(float);
    GstBuffer *buffer = NULL;
    if (audio.list.mNumberBuffers == 2 && planes[0].mDataByteSize >= size &&
        planes[1].mDataByteSize >= size && planes[0].mData && planes[1].mData) {
        const float *left = planes[0].mData, *right = planes[1].mData;
        float *stereo = g_malloc(2 * size);
        for (CMItemCount i = 0; i < frames; i++) {
            stereo[2*i] = left[i];
            stereo[2*i+1] = right[i];
        }
        buffer = gst_buffer_new_wrapped(stereo, 2 * size);
    } else if (audio.list.mNumberBuffers == 1 && planes[0].mDataByteSize >= 2 * size && planes[0].mData) {
        buffer = gst_buffer_new_memdup(planes[0].mData, 2 * size);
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
                    display = content.displays.firstObject;
                    dispatch_semaphore_signal(ready);
                }];
            if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)) || !display)
                return NULL;
            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
            SCStreamConfiguration *config = [SCStreamConfiguration new];
            config.width = 16;
            config.height = 16;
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
                [owner.stream removeStreamOutput:owner.output type:SCStreamOutputTypeAudio error:NULL];
            }];
        }
    }
}
