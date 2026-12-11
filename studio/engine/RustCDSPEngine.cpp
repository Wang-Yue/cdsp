#include "engine/CDSPEngine.h"

#include <QByteArray>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QString>

#include <cstddef>
#include <cstdint>
#include <mutex>
#include <utility>

struct StudioEngineResult {
    bool success;
    uint32_t error_kind;
    char message[256];
};

struct StudioEngineStatus {
    uint32_t state;
    uint32_t stop_reason;
    int32_t format_change_rate;
    char message[256];
};

struct StudioF32Buffer {
    float* data;
    size_t len;
};

struct StudioVuLevels {
    StudioF32Buffer playback_rms;
    StudioF32Buffer playback_peak;
    StudioF32Buffer capture_rms;
    StudioF32Buffer capture_peak;
};

struct StudioBytes {
    uint8_t* data;
    size_t len;
};

struct StudioSpectrum {
    bool success;
    StudioF32Buffer frequencies;
    StudioF32Buffer magnitudes;
    StudioBytes error;
};

struct StudioAudioSamples {
    bool success;
    StudioF32Buffer* channels;
    size_t channel_count;
    StudioBytes error;
};

struct StudioJsonResult {
    bool success;
    StudioBytes json;
    StudioBytes error;
};

using StudioLogCallback = void (*)(const char*, const char*, const char*, void*);

extern "C" {
CamillaEngine* studio_engine_create();
void studio_engine_free(CamillaEngine* engine);
StudioEngineResult studio_engine_set_config(CamillaEngine* engine, const char* json);
void studio_engine_stop(CamillaEngine* engine);
void studio_engine_set_fader_volume(CamillaEngine* engine, uint32_t fader, float db);
void studio_engine_set_fader_mute(CamillaEngine* engine, uint32_t fader, bool mute);
float studio_engine_get_fader_volume(const CamillaEngine* engine, uint32_t fader);
bool studio_engine_is_fader_muted(const CamillaEngine* engine, uint32_t fader);
StudioEngineStatus studio_engine_get_status(const CamillaEngine* engine);
StudioVuLevels studio_engine_get_vu_levels(const CamillaEngine* engine);
StudioSpectrum studio_engine_get_spectrum(const CamillaEngine* engine, bool is_capture, int32_t channel,
                                          double min_freq, double max_freq, size_t n_bins);
StudioAudioSamples studio_engine_get_samples(const CamillaEngine* engine, bool is_capture, size_t n_frames);
StudioBytes studio_engine_get_available_devices(const CamillaEngine* engine, const char* backend, bool input);
StudioJsonResult studio_engine_get_device_capabilities(const CamillaEngine* engine, const char* backend,
                                                        const char* device, bool input);
void studio_engine_free_bytes(StudioBytes bytes);
void studio_engine_free_vu_levels(StudioVuLevels levels);
void studio_engine_free_spectrum(StudioSpectrum spectrum);
void studio_engine_free_samples(StudioAudioSamples samples);
void studio_engine_free_json_result(StudioJsonResult result);
void studio_engine_set_log_level(const char* level);
void studio_engine_set_log_callback(StudioLogCallback callback, void* user_data);
}

namespace {
CDSPEngine::LogCallback s_logCallback;
std::mutex s_logMutex;

std::string asString(const char* value) {
    return value ? value : "";
}

std::string copyBytes(const StudioBytes& bytes) {
    if (!bytes.data || bytes.len == 0)
        return {};
    return std::string(reinterpret_cast<const char*>(bytes.data), bytes.len);
}

std::string consumeBytes(StudioBytes bytes) {
    std::string result = copyBytes(bytes);
    studio_engine_free_bytes(bytes);
    return result;
}

void copyBuffer(const StudioF32Buffer& buffer, std::vector<float>& output) {
    if (buffer.data && buffer.len > 0)
        output.assign(buffer.data, buffer.data + buffer.len);
}

void onStudioLog(const char* level, const char* label, const char* message, void*) {
    CDSPEngine::LogCallback callback;
    {
        std::lock_guard<std::mutex> lock(s_logMutex);
        callback = s_logCallback;
    }
    if (callback)
        callback(asString(level), asString(label), asString(message));
}
} // namespace

CDSPEngine::CDSPEngine() : m_engine(studio_engine_create()) {}

CDSPEngine::~CDSPEngine() {
    if (m_engine)
        studio_engine_free(m_engine);
}

bool CDSPEngine::start(const std::string& configJson, std::string& errorMessage) {
    errorMessage.clear();
    if (!m_engine)
        return false;

    const StudioEngineResult result = studio_engine_set_config(m_engine, configJson.c_str());
    if (result.success)
        return true;

    const std::string detail = result.message;
    errorMessage = result.error_kind == 1 ? "Config parse error: " + detail : "Command send error: " + detail;
    return false;
}

bool CDSPEngine::setConfig(const std::string& configJson, std::string& errorMessage) {
    return start(configJson, errorMessage);
}

void CDSPEngine::stop() {
    if (m_engine)
        studio_engine_stop(m_engine);
}

void CDSPEngine::poll() {
}

void CDSPEngine::setFaderVolume(Fader fader, float db, bool instant) {
    if (m_engine)
        studio_engine_set_fader_volume(m_engine, static_cast<uint32_t>(fader), db);
}

void CDSPEngine::setFaderMute(Fader fader, bool mute) {
    if (m_engine)
        studio_engine_set_fader_mute(m_engine, static_cast<uint32_t>(fader), mute);
}

float CDSPEngine::getFaderVolume(Fader fader) const {
    return m_engine ? studio_engine_get_fader_volume(m_engine, static_cast<uint32_t>(fader)) : 0.0f;
}

bool CDSPEngine::isFaderMuted(Fader fader) const {
    return m_engine && studio_engine_is_fader_muted(m_engine, static_cast<uint32_t>(fader));
}

StateUpdate CDSPEngine::getStatus() const {
    StateUpdate result;
    if (!m_engine)
        return result;

    const StudioEngineStatus status = studio_engine_get_status(m_engine);
    switch (status.state) {
    case 2:
        result.state = ProcessingState::Running;
        break;
    case 3:
        result.state = ProcessingState::Paused;
        break;
    case 1:
        result.state = ProcessingState::Starting;
        break;
    case 4:
        result.state = ProcessingState::Stalled;
        break;
    case 0:
    default:
        result.state = ProcessingState::Inactive;
        break;
    }

    switch (status.stop_reason) {
    case 1:
        result.stopReason.type = StopReasonType::Done;
        break;
    case 2:
        result.stopReason.type = StopReasonType::CaptureError;
        result.stopReason.message = status.message;
        break;
    case 3:
        result.stopReason.type = StopReasonType::PlaybackError;
        result.stopReason.message = status.message;
        break;
    case 4:
        result.stopReason.type = StopReasonType::CaptureFormatChange;
        result.stopReason.formatChangeRate = status.format_change_rate;
        break;
    case 5:
        result.stopReason.type = StopReasonType::PlaybackFormatChange;
        result.stopReason.formatChangeRate = status.format_change_rate;
        break;
    case 6:
        result.stopReason.type = StopReasonType::UnknownError;
        result.stopReason.message = status.message;
        break;
    case 0:
    default:
        result.stopReason.type = StopReasonType::None;
        break;
    }
    return result;
}

VuLevels CDSPEngine::getVuLevels() const {
    VuLevels result;
    if (!m_engine)
        return result;

    const StudioVuLevels levels = studio_engine_get_vu_levels(m_engine);
    copyBuffer(levels.playback_rms, result.playback_rms);
    copyBuffer(levels.playback_peak, result.playback_peak);
    copyBuffer(levels.capture_rms, result.capture_rms);
    copyBuffer(levels.capture_peak, result.capture_peak);
    studio_engine_free_vu_levels(levels);
    return result;
}

bool CDSPEngine::getSpectrum(bool isCapture, int channel, double minFreq, double maxFreq, size_t nBins,
                             SpectrumData& outSpectrum) const {
    if (!m_engine || nBins == 0)
        return false;

    const StudioSpectrum spectrum = studio_engine_get_spectrum(
        m_engine, isCapture, channel, minFreq, maxFreq, nBins);
    if (!spectrum.success) {
        outSpectrum.frequencies.clear();
        outSpectrum.magnitudes.clear();
        studio_engine_free_spectrum(spectrum);
        return false;
    }
    copyBuffer(spectrum.frequencies, outSpectrum.frequencies);
    copyBuffer(spectrum.magnitudes, outSpectrum.magnitudes);
    studio_engine_free_spectrum(spectrum);
    return true;
}

bool CDSPEngine::getSamples(bool isCapture, size_t nFrames, AudioSamplesData& outSamples) const {
    if (!m_engine || nFrames == 0)
        return false;

    const StudioAudioSamples samples = studio_engine_get_samples(m_engine, isCapture, nFrames);
    if (!samples.success) {
        studio_engine_free_samples(samples);
        return false;
    }
    if (samples.channel_count == 0) {
        outSamples.channels.clear();
        studio_engine_free_samples(samples);
        return true;
    }

    outSamples.channels.resize(samples.channel_count);
    for (size_t channel = 0; channel < samples.channel_count; ++channel) {
        copyBuffer(samples.channels[channel], outSamples.channels[channel]);
    }
    studio_engine_free_samples(samples);
    return true;
}

std::vector<AudioDevice> CDSPEngine::getAvailableDevices(const std::string& backend, bool input) const {
    std::vector<AudioDevice> result;
    const std::string json = consumeBytes(studio_engine_get_available_devices(m_engine, backend.c_str(), input));
    const QJsonDocument document = QJsonDocument::fromJson(QByteArray(json.data(), static_cast<qsizetype>(json.size())));
    if (document.isArray()) {
        const QJsonArray devices = document.array();
        result.reserve(static_cast<size_t>(devices.size()));
        for (const QJsonValue& value : devices) {
            const QJsonObject device = value.toObject();
            result.push_back({device.value("id").toString().toStdString(),
                              device.value("name").toString().toStdString()});
        }
    }
    return result;
}

std::optional<AudioDeviceDescriptor>
CDSPEngine::getDeviceCapabilities(const std::string& backend, const std::string& device, bool isCapture) const {
    const StudioJsonResult response =
        studio_engine_get_device_capabilities(m_engine, backend.c_str(), device.c_str(), isCapture);
    const std::string json = copyBytes(response.json);
    const std::string error = copyBytes(response.error);
    studio_engine_free_json_result(response);
    if (!response.success) {
        CDSPEngine::LogCallback callback;
        {
            std::lock_guard<std::mutex> lock(s_logMutex);
            callback = s_logCallback;
        }
        if (callback)
            callback("ERROR", "CDSPEngine", "Device capabilities error: " + error);
        return std::nullopt;
    }

    const QJsonDocument document = QJsonDocument::fromJson(QByteArray(json.data(), static_cast<qsizetype>(json.size())));
    return document.isObject() ? std::optional<AudioDeviceDescriptor>(AudioDeviceDescriptor::fromJson(document.object()))
                               : std::nullopt;
}

void CDSPEngine::setLogLevel(const std::string& levelStr) {
    studio_engine_set_log_level(levelStr.c_str());
}

void CDSPEngine::setLogCallback(LogCallback callback) {
    {
        std::lock_guard<std::mutex> lock(s_logMutex);
        s_logCallback = std::move(callback);
    }
    studio_engine_set_log_callback(onStudioLog, nullptr);
}