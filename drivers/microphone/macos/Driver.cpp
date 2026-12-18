#include "../Timeline.hpp"
#include <aspl/Driver.hpp>
#include <aspl/ControlRequestHandler.hpp>
#include <aspl/IORequestHandler.hpp>

namespace {
class Microphone final : public aspl::IORequestHandler, public aspl::ControlRequestHandler {
    Timeline audio;
public:
    OSStatus OnStartIO() override {
        audio.reset();
        return kAudioHardwareNoError;
    }

    void OnStopIO() override { audio.reset(); }

    void OnWriteMixedOutput(const std::shared_ptr<aspl::Stream>&,
                            Float64, Float64 time, const void* samples, UInt32 bytes) override {
        audio.write(static_cast<int64_t>(time), samples, bytes);
    }

    void OnReadClientInput(const std::shared_ptr<aspl::Client>&,
                           const std::shared_ptr<aspl::Stream>&,
                           Float64, Float64 time, void* samples, UInt32 bytes) override {
        audio.read(static_cast<int64_t>(time), samples, bytes);
    }
};

std::shared_ptr<aspl::Driver> makeDriver() {
    auto context = std::make_shared<aspl::Context>();
    aspl::DeviceParameters params;
    params.Name = "Computer Link Microphone";
    params.Manufacturer = "Computer Link";
    params.DeviceUID = "com.computer-link.microphone";
    params.ModelUID = params.DeviceUID;
    params.SampleRate = 48000;
    params.ChannelCount = 2;
    params.CanBeDefault = false;
    params.CanBeDefaultForSystemSounds = false;
    params.EnableMixing = true;

    auto device = std::make_shared<aspl::Device>(context, params);
    device->AddStreamAsync(aspl::Direction::Output);
    device->AddStreamAsync(aspl::Direction::Input);
    auto mic = std::make_shared<Microphone>();
    device->SetIOHandler(mic);
    device->SetControlHandler(mic);
    auto plugin = std::make_shared<aspl::Plugin>(context);
    plugin->AddDevice(device);
    return std::make_shared<aspl::Driver>(context, plugin);
}
}

extern "C" void* ComputerLinkMicFactory(CFAllocatorRef, CFUUIDRef type) {
    if (!CFEqual(type, kAudioServerPlugInTypeUUID)) return nullptr;
    static auto driver = makeDriver();
    return driver->GetReference();
}
