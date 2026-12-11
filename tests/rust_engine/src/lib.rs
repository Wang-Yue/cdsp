use camillalib::{
    config, ControllerMessage, ExitState, ProcessingState, SharedConfigs, StatusStructs, StopReason,
};
use crossbeam_channel::{bounded, Sender};
use log::{debug, Level, LevelFilter, Metadata, Record};
use parking_lot::Mutex;
use serde::Serialize;
use std::ffi::CStr;
use std::os::raw::{c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

type LogCallback =
    Option<unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, *mut c_void)>;

struct RustLogger {
    callback: Mutex<
        Option<(
            unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, *mut c_void),
            usize,
        )>,
    >,
}

static LOGGER: RustLogger = RustLogger {
    callback: Mutex::new(None),
};
static LOGGER_INITIALIZED: AtomicBool = AtomicBool::new(false);

impl log::Log for RustLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let callback = *self.callback.lock();
        if let Some((callback, user_data)) = callback {
            let level = match record.level() {
                Level::Error => "ERROR\0",
                Level::Warn => "WARN\0",
                Level::Info => "INFO\0",
                Level::Debug => "DEBUG\0",
                Level::Trace => "TRACE\0",
            };
            let label = std::ffi::CString::new(record.target()).unwrap_or_default();
            let message = format!("{}", record.args()).replace('\0', " ");
            let message = std::ffi::CString::new(message).unwrap_or_default();
            unsafe {
                callback(
                    level.as_ptr() as *const c_char,
                    label.as_ptr(),
                    message.as_ptr(),
                    user_data as *mut c_void,
                );
            }
        }
    }

    fn flush(&self) {}
}

fn init_logger() {
    if !LOGGER_INITIALIZED.swap(true, Ordering::SeqCst) {
        let _ = log::set_logger(&LOGGER);
        log::set_max_level(LevelFilter::Info);
    }
}

#[repr(C)]
pub struct EngineResult {
    success: bool,
    error_kind: u32,
    message: [c_char; 256],
}

#[repr(C)]
pub struct EngineStatus {
    state: u32,
    stop_reason: u32,
    format_change_rate: i32,
    message: [c_char; 256],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct F32Buffer {
    data: *mut f32,
    len: usize,
}

#[repr(C)]
pub struct VuLevels {
    playback_rms: F32Buffer,
    playback_peak: F32Buffer,
    capture_rms: F32Buffer,
    capture_peak: F32Buffer,
}

#[repr(C)]
pub struct Spectrum {
    success: bool,
    frequencies: F32Buffer,
    magnitudes: F32Buffer,
    error: Bytes,
}

#[repr(C)]
pub struct AudioSamples {
    success: bool,
    channels: *mut F32Buffer,
    channel_count: usize,
    error: Bytes,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Bytes {
    data: *mut u8,
    len: usize,
}

#[repr(C)]
pub struct JsonResult {
    success: bool,
    json: Bytes,
    error: Bytes,
}

fn copy_message(destination: &mut [c_char], message: &str) {
    let bytes = message.as_bytes();
    let len = bytes.len().min(destination.len().saturating_sub(1));
    for (out, byte) in destination.iter_mut().zip(bytes.iter()).take(len) {
        *out = *byte as c_char;
    }
    if let Some(last) = destination.get_mut(len) {
        *last = 0;
    }
}

fn into_raw_slice<T>(values: Vec<T>) -> (*mut T, usize) {
    if values.is_empty() {
        return (ptr::null_mut(), 0);
    }
    let boxed = values.into_boxed_slice();
    let len = boxed.len();
    (Box::into_raw(boxed) as *mut T, len)
}

fn into_f32_buffer(values: Vec<f32>) -> F32Buffer {
    let (data, len) = into_raw_slice(values);
    F32Buffer { data, len }
}

fn into_bytes(values: Vec<u8>) -> Bytes {
    let (data, len) = into_raw_slice(values);
    Bytes { data, len }
}

unsafe fn free_slice<T>(data: *mut T, len: usize) {
    if !data.is_null() && len > 0 {
        drop(Box::from_raw(ptr::slice_from_raw_parts_mut(data, len)));
    }
}

fn fader_index(fader: u32) -> usize {
    (fader as usize).min(4)
}

pub struct CamillaEngine {
    tx_command: Sender<ControllerMessage>,
    status_structs: StatusStructs,
    active_config: Arc<Mutex<Option<config::Configuration>>>,
}

impl CamillaEngine {
    fn new() -> Self {
        init_logger();
        let (tx_command, rx_command) = bounded(10);
        let active_config = Arc::new(Mutex::new(None));
        let status_structs = StatusStructs::default();
        let engine = Self {
            tx_command: tx_command.clone(),
            status_structs: status_structs.clone(),
            active_config: active_config.clone(),
        };

        std::thread::spawn(move || {
            let previous_config = Arc::new(Mutex::new(None));
            loop {
                loop {
                    if active_config.lock().is_some() && rx_command.is_empty() {
                        break;
                    }
                    match rx_command.recv() {
                        Ok(ControllerMessage::ConfigChanged(new_config, _)) => {
                            *active_config.lock() = Some(*new_config);
                            camillalib::set_stop_reason(&status_structs.status, StopReason::None);
                        }
                        Ok(ControllerMessage::Stop) => *active_config.lock() = None,
                        Ok(ControllerMessage::Exit) | Err(_) => return,
                    }
                }

                let configs = SharedConfigs {
                    active: active_config.clone(),
                    previous: previous_config.clone(),
                };
                let exit =
                    camillalib::engine::run(configs, status_structs.clone(), rx_command.clone());
                debug!("Rust engine stopped: {:?}", exit);
                if matches!(exit, Ok(ExitState::Exit)) {
                    return;
                }
            }
        });
        engine
    }

    fn set_config(&self, json: &str) -> Result<(), (u32, String)> {
        let config: config::Configuration =
            serde_json::from_str(json).map_err(|error| (1, error.to_string()))?;
        self.tx_command
            .send(ControllerMessage::ConfigChanged(
                Box::new(config),
                Default::default(),
            ))
            .map_err(|error| (2, error.to_string()))
    }

    fn stop(&self) {
        let _ = self.tx_command.send(ControllerMessage::Stop);
    }

    fn set_fader_volume(&self, fader: u32, db: f32) {
        self.status_structs
            .processing
            .set_target_volume(fader_index(fader), db);
    }

    fn set_fader_mute(&self, fader: u32, mute: bool) {
        self.status_structs
            .processing
            .set_mute(fader_index(fader), mute);
    }

    fn get_fader_volume(&self, fader: u32) -> f32 {
        self.status_structs
            .processing
            .target_volume(fader_index(fader))
    }

    fn is_fader_muted(&self, fader: u32) -> bool {
        self.status_structs.processing.is_mute(fader_index(fader))
    }

    fn get_status(&self) -> EngineStatus {
        let capture = self.status_structs.capture.read();
        let status = self.status_structs.status.read();
        let state = match capture.state {
            ProcessingState::Inactive => 0,
            ProcessingState::Starting => 1,
            ProcessingState::Running => 2,
            ProcessingState::Paused => 3,
            ProcessingState::Stalled => 4,
        };
        let mut result = EngineStatus {
            state,
            stop_reason: 0,
            format_change_rate: 0,
            message: [0; 256],
        };
        match &status.stop_reason {
            StopReason::None => {}
            StopReason::Done => result.stop_reason = 1,
            StopReason::CaptureError(message) => {
                result.stop_reason = 2;
                copy_message(&mut result.message, message);
            }
            StopReason::PlaybackError(message) => {
                result.stop_reason = 3;
                copy_message(&mut result.message, message);
            }
            StopReason::CaptureFormatChange(rate) => {
                result.stop_reason = 4;
                result.format_change_rate = *rate as i32;
            }
            StopReason::PlaybackFormatChange(rate) => {
                result.stop_reason = 5;
                result.format_change_rate = *rate as i32;
            }
            StopReason::UnknownError(message) => {
                result.stop_reason = 6;
                copy_message(&mut result.message, message);
            }
        }
        result
    }

    fn get_vu_levels(&self) -> VuLevels {
        let playback = self.status_structs.playback.read();
        let capture = self.status_structs.capture.read();
        let playback_rms = playback
            .signal_rms
            .last_sqrt()
            .map(|data| {
                data.values
                    .iter()
                    .map(|&value| camillalib::utils::decibels::linear_to_db(value))
                    .collect()
            })
            .unwrap_or_default();
        let playback_peak = playback
            .signal_peak
            .last()
            .map(|data| {
                data.values
                    .iter()
                    .map(|&value| camillalib::utils::decibels::linear_to_db(value))
                    .collect()
            })
            .unwrap_or_default();
        let capture_rms = capture
            .signal_rms
            .last_sqrt()
            .map(|data| {
                data.values
                    .iter()
                    .map(|&value| camillalib::utils::decibels::linear_to_db(value))
                    .collect()
            })
            .unwrap_or_default();
        let capture_peak = capture
            .signal_peak
            .last()
            .map(|data| {
                data.values
                    .iter()
                    .map(|&value| camillalib::utils::decibels::linear_to_db(value))
                    .collect()
            })
            .unwrap_or_default();
        VuLevels {
            playback_rms: into_f32_buffer(playback_rms),
            playback_peak: into_f32_buffer(playback_peak),
            capture_rms: into_f32_buffer(capture_rms),
            capture_peak: into_f32_buffer(capture_peak),
        }
    }

    fn get_spectrum(
        &self,
        is_capture: bool,
        channel: Option<usize>,
        min_freq: f64,
        max_freq: f64,
        n_bins: usize,
    ) -> Result<Spectrum, String> {
        camillalib::spectrum::request_spectrum_data();
        let samplerate = self
            .active_config
            .lock()
            .as_ref()
            .map(|config| {
                if is_capture {
                    config
                        .devices
                        .capture_samplerate
                        .map(|rate| rate.get())
                        .unwrap_or_else(|| config.devices.samplerate.get())
                } else {
                    config.devices.samplerate.get()
                }
            })
            .unwrap_or(0);
        if samplerate == 0 {
            return Err("Samplerate is 0".to_string());
        }

        let data = if is_capture {
            let capture = self.status_structs.capture.read();
            camillalib::spectrum::compute_spectrum(
                &capture.audio_buffer,
                min_freq,
                max_freq,
                n_bins,
                channel,
                samplerate,
            )
        } else {
            let playback = self.status_structs.playback.read();
            camillalib::spectrum::compute_spectrum(
                &playback.audio_buffer,
                min_freq,
                max_freq,
                n_bins,
                channel,
                samplerate,
            )
        }
        .map_err(|error| format!("{:?}", error))?;

        Ok(Spectrum {
            success: true,
            frequencies: into_f32_buffer(data.frequencies.to_vec()),
            magnitudes: into_f32_buffer(data.magnitudes),
            error: into_bytes(Vec::new()),
        })
    }

    fn get_samples(&self, is_capture: bool, n_frames: usize) -> Result<AudioSamples, String> {
        camillalib::spectrum::request_spectrum_data();
        let channel_count = self
            .active_config
            .lock()
            .as_ref()
            .map(|config| {
                if is_capture {
                    config.devices.capture.channels()
                } else {
                    config.devices.playback.channels()
                }
            })
            .unwrap_or(2);

        let channels = if is_capture {
            let capture = self.status_structs.capture.read();
            (0..channel_count)
                .map(|channel| capture.audio_buffer.read_latest(n_frames, Some(channel)))
                .collect::<Option<Vec<_>>>()
        } else {
            let playback = self.status_structs.playback.read();
            (0..channel_count)
                .map(|channel| playback.audio_buffer.read_latest(n_frames, Some(channel)))
                .collect::<Option<Vec<_>>>()
        }
        .ok_or_else(|| "Insufficient data or buffer empty".to_string())?;

        let buffers = channels.into_iter().map(into_f32_buffer).collect();
        let (channels, channel_count) = into_raw_slice(buffers);
        Ok(AudioSamples {
            success: true,
            channels,
            channel_count,
            error: into_bytes(Vec::new()),
        })
    }

    fn get_available_devices(&self, backend: &str, input: bool) -> Vec<DeviceInfo> {
        camillalib::list_available_devices(backend, input)
            .into_iter()
            .map(|(id, name)| DeviceInfo { id, name })
            .collect()
    }

    fn get_device_capabilities(
        &self,
        backend: &str,
        device: &str,
        input: bool,
    ) -> Result<String, String> {
        let capabilities = camillalib::get_device_capabilities(backend, device, input)
            .map_err(|error| format!("{:?}", error))?;
        serde_json::to_string(&capabilities).map_err(|error| error.to_string())
    }
}

#[derive(Serialize)]
struct DeviceInfo {
    id: String,
    name: String,
}

#[no_mangle]
pub extern "C" fn studio_engine_create() -> *mut CamillaEngine {
    Box::into_raw(Box::new(CamillaEngine::new()))
}

#[no_mangle]
pub extern "C" fn studio_engine_free(engine: *mut CamillaEngine) {
    if !engine.is_null() {
        let engine = unsafe { Box::from_raw(engine) };
        let _ = engine.tx_command.send(ControllerMessage::Exit);
    }
}

#[no_mangle]
pub extern "C" fn studio_engine_set_config(
    engine: *mut CamillaEngine,
    json: *const c_char,
) -> EngineResult {
    let mut result = EngineResult {
        success: false,
        error_kind: 0,
        message: [0; 256],
    };
    if engine.is_null() || json.is_null() {
        result.error_kind = 2;
        copy_message(&mut result.message, "Invalid engine or config pointer");
        return result;
    }
    let json = unsafe { CStr::from_ptr(json) }.to_string_lossy();
    match unsafe { &*engine }.set_config(&json) {
        Ok(()) => result.success = true,
        Err((kind, message)) => {
            result.error_kind = kind;
            copy_message(&mut result.message, &message);
        }
    }
    result
}

#[no_mangle]
pub extern "C" fn studio_engine_stop(engine: *mut CamillaEngine) {
    if let Some(engine) = unsafe { engine.as_ref() } {
        engine.stop();
    }
}

#[no_mangle]
pub extern "C" fn studio_engine_set_fader_volume(engine: *mut CamillaEngine, fader: u32, db: f32) {
    if let Some(engine) = unsafe { engine.as_ref() } {
        engine.set_fader_volume(fader, db);
    }
}

#[no_mangle]
pub extern "C" fn studio_engine_set_fader_mute(engine: *mut CamillaEngine, fader: u32, mute: bool) {
    if let Some(engine) = unsafe { engine.as_ref() } {
        engine.set_fader_mute(fader, mute);
    }
}

#[no_mangle]
pub extern "C" fn studio_engine_get_fader_volume(engine: *const CamillaEngine, fader: u32) -> f32 {
    unsafe { engine.as_ref() }
        .map(|engine| engine.get_fader_volume(fader))
        .unwrap_or_default()
}

#[no_mangle]
pub extern "C" fn studio_engine_is_fader_muted(engine: *const CamillaEngine, fader: u32) -> bool {
    unsafe { engine.as_ref() }.is_some_and(|engine| engine.is_fader_muted(fader))
}

#[no_mangle]
pub extern "C" fn studio_engine_get_status(engine: *const CamillaEngine) -> EngineStatus {
    unsafe { engine.as_ref() }
        .map(CamillaEngine::get_status)
        .unwrap_or(EngineStatus {
            state: 0,
            stop_reason: 0,
            format_change_rate: 0,
            message: [0; 256],
        })
}

#[no_mangle]
pub extern "C" fn studio_engine_get_vu_levels(engine: *const CamillaEngine) -> VuLevels {
    unsafe { engine.as_ref() }
        .map(CamillaEngine::get_vu_levels)
        .unwrap_or(VuLevels {
            playback_rms: into_f32_buffer(Vec::new()),
            playback_peak: into_f32_buffer(Vec::new()),
            capture_rms: into_f32_buffer(Vec::new()),
            capture_peak: into_f32_buffer(Vec::new()),
        })
}

#[no_mangle]
pub extern "C" fn studio_engine_get_spectrum(
    engine: *const CamillaEngine,
    is_capture: bool,
    channel: i32,
    min_freq: f64,
    max_freq: f64,
    n_bins: usize,
) -> Spectrum {
    match unsafe { engine.as_ref() }
        .ok_or_else(|| "Engine is unavailable".to_string())
        .and_then(|engine| {
            engine.get_spectrum(
                is_capture,
                (channel >= 0).then_some(channel as usize),
                min_freq,
                max_freq,
                n_bins,
            )
        }) {
        Ok(result) => result,
        Err(error) => Spectrum {
            success: false,
            frequencies: into_f32_buffer(Vec::new()),
            magnitudes: into_f32_buffer(Vec::new()),
            error: into_bytes(error.into_bytes()),
        },
    }
}

#[no_mangle]
pub extern "C" fn studio_engine_get_samples(
    engine: *const CamillaEngine,
    is_capture: bool,
    n_frames: usize,
) -> AudioSamples {
    match unsafe { engine.as_ref() }
        .ok_or_else(|| "Engine is unavailable".to_string())
        .and_then(|engine| engine.get_samples(is_capture, n_frames))
    {
        Ok(result) => result,
        Err(error) => AudioSamples {
            success: false,
            channels: ptr::null_mut(),
            channel_count: 0,
            error: into_bytes(error.into_bytes()),
        },
    }
}

#[no_mangle]
pub extern "C" fn studio_engine_get_available_devices(
    engine: *const CamillaEngine,
    backend: *const c_char,
    input: bool,
) -> Bytes {
    let Some(engine) = (unsafe { engine.as_ref() }) else {
        return into_bytes(Vec::new());
    };
    if backend.is_null() {
        return into_bytes(Vec::new());
    }
    let backend = unsafe { CStr::from_ptr(backend) }.to_string_lossy();
    let json =
        serde_json::to_vec(&engine.get_available_devices(&backend, input)).unwrap_or_default();
    into_bytes(json)
}

#[no_mangle]
pub extern "C" fn studio_engine_get_device_capabilities(
    engine: *const CamillaEngine,
    backend: *const c_char,
    device: *const c_char,
    input: bool,
) -> JsonResult {
    let mut result = JsonResult {
        success: false,
        json: into_bytes(Vec::new()),
        error: into_bytes(Vec::new()),
    };
    let Some(engine) = (unsafe { engine.as_ref() }) else {
        result.error = into_bytes(b"Engine is unavailable".to_vec());
        return result;
    };
    if backend.is_null() || device.is_null() {
        result.error = into_bytes(b"Invalid device query".to_vec());
        return result;
    }
    let backend = unsafe { CStr::from_ptr(backend) }.to_string_lossy();
    let device = unsafe { CStr::from_ptr(device) }.to_string_lossy();
    match engine.get_device_capabilities(&backend, &device, input) {
        Ok(json) => {
            result.success = true;
            result.json = into_bytes(json.into_bytes());
        }
        Err(error) => result.error = into_bytes(error.into_bytes()),
    }
    result
}

#[no_mangle]
pub extern "C" fn studio_engine_free_f32_buffer(buffer: F32Buffer) {
    unsafe { free_slice(buffer.data, buffer.len) };
}

#[no_mangle]
pub extern "C" fn studio_engine_free_bytes(bytes: Bytes) {
    unsafe { free_slice(bytes.data, bytes.len) };
}

#[no_mangle]
pub extern "C" fn studio_engine_free_vu_levels(levels: VuLevels) {
    for buffer in [
        levels.playback_rms,
        levels.playback_peak,
        levels.capture_rms,
        levels.capture_peak,
    ] {
        unsafe { free_slice(buffer.data, buffer.len) };
    }
}

#[no_mangle]
pub extern "C" fn studio_engine_free_spectrum(spectrum: Spectrum) {
    unsafe {
        free_slice(spectrum.frequencies.data, spectrum.frequencies.len);
        free_slice(spectrum.magnitudes.data, spectrum.magnitudes.len);
        free_slice(spectrum.error.data, spectrum.error.len);
    }
}

#[no_mangle]
pub extern "C" fn studio_engine_free_samples(samples: AudioSamples) {
    if !samples.channels.is_null() {
        let channels =
            unsafe { std::slice::from_raw_parts_mut(samples.channels, samples.channel_count) };
        for channel in channels.iter() {
            unsafe { free_slice(channel.data, channel.len) };
        }
        unsafe { free_slice(samples.channels, samples.channel_count) };
    }
    unsafe { free_slice(samples.error.data, samples.error.len) };
}

#[no_mangle]
pub extern "C" fn studio_engine_free_json_result(result: JsonResult) {
    unsafe {
        free_slice(result.json.data, result.json.len);
        free_slice(result.error.data, result.error.len);
    }
}

#[no_mangle]
pub extern "C" fn studio_engine_set_log_level(level: *const c_char) {
    init_logger();
    if level.is_null() {
        return;
    }
    let level = unsafe { CStr::from_ptr(level) }
        .to_string_lossy()
        .to_lowercase();
    let filter = match level.as_str() {
        "off" => LevelFilter::Off,
        "error" => LevelFilter::Error,
        "warn" | "warning" => LevelFilter::Warn,
        "debug" => LevelFilter::Debug,
        "trace" => LevelFilter::Trace,
        _ => LevelFilter::Info,
    };
    log::set_max_level(filter);
}

#[no_mangle]
pub extern "C" fn studio_engine_set_log_callback(callback: LogCallback, user_data: *mut c_void) {
    init_logger();
    *LOGGER.callback.lock() = callback.map(|callback| (callback, user_data as usize));
}
