//! WASAPI loopback capture.
//!
//! Event-driven, so the thread sleeps until Windows has a block ready (typically every 10 ms).
//! Windows mixes a block about one period before its own loudspeakers play it, which gives the
//! network a head start over local playback.

use super::{Capture, CaptureBackend, CaptureSource};
use crate::audio::types::{CHANNELS, SAMPLE_RATE};
use crate::audio::{find_device, unique_labels};
use crate::time::now_us;
use anyhow::{Context, Result};
use std::time::{Duration, Instant};
use windows::core::{Owned, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// Room for a delayed capture thread, in units of 100 ns. Adds no latency, because data is read
/// as soon as it appears.
const BUFFER: i64 = 100 * 10_000;
const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

pub struct Wasapi;

/// Keeps COM initialised on the current thread.
struct Com(bool);

impl Com {
    fn init() -> Self {
        // Fails harmlessly if the thread already uses another model, as the GUI thread does.
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() }
        }
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    Ok(unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }?)
}

fn take_string(s: PWSTR) -> String {
    unsafe {
        let text = s.to_string().unwrap_or_default();
        CoTaskMemFree(Some(s.0 as _));
        text
    }
}

fn friendly_name(device: &IMMDevice) -> Result<String> {
    let value =
        unsafe { device.OpenPropertyStore(STGM_READ)?.GetValue(&PKEY_Device_FriendlyName)? };
    Ok(value.to_string())
}

/// Active output devices with unique names.
fn render_devices(enumerator: &IMMDeviceEnumerator) -> Result<Vec<(String, IMMDevice)>> {
    let devices: Vec<_> = unsafe {
        let list = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        (0..list.GetCount()?).filter_map(|i| list.Item(i).ok()).collect()
    };
    let names = devices.iter().map(|d| friendly_name(d).unwrap_or_else(|_| "Unknown".into()));
    Ok(unique_labels(names).into_iter().zip(devices).collect())
}

fn default_device(enumerator: &IMMDeviceEnumerator) -> Result<(String, IMMDevice)> {
    unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        Ok((take_string(device.GetId()?), device))
    }
}

impl CaptureBackend for Wasapi {
    fn devices(&self) -> Result<Vec<String>> {
        let _com = Com::init();
        Ok(render_devices(&enumerator()?)?.into_iter().map(|d| d.0).collect())
    }

    fn open(&self, device: Option<&str>) -> Result<Box<dyn CaptureSource>> {
        Ok(Box::new(Loopback::open(device)?))
    }
}

struct Loopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    ready: Owned<HANDLE>,
    silence: Vec<f32>,
    /// Of the performance counter, which WASAPI's timestamps count.
    frequency: i64,
    enumerator: IMMDeviceEnumerator,
    /// Set when following the system default.
    default_id: Option<String>,
    next_check: Instant,
    // Last, because everything above must be released before COM is.
    _com: Com,
}

impl Loopback {
    fn open(name: Option<&str>) -> Result<Self> {
        let com = Com::init();
        let enumerator = enumerator()?;
        let (device, default_id) = match name {
            Some(name) => {
                let found = find_device(render_devices(&enumerator)?, name);
                let found =
                    found.with_context(|| format!("Audio device '{name}' is not available"))?;
                (found, None)
            }
            None => {
                let (id, device) =
                    default_device(&enumerator).context("There is no audio output device")?;
                (device, Some(id))
            }
        };
        let block = (CHANNELS * size_of::<f32>()) as u16;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * block as u32,
            nBlockAlign: block,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                // Windows converts from whatever rate and channel count the device uses.
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER,
                0,
                &format,
                None,
            )?;
            let ready = Owned::new(CreateEventW(None, false, false, None)?);
            client.SetEventHandle(*ready)?;
            let capture = client.GetService()?;
            let mut frequency = 0;
            QueryPerformanceFrequency(&mut frequency)?;
            client.Start()?;
            Ok(Self {
                client,
                capture,
                ready,
                silence: vec![],
                frequency,
                enumerator,
                default_id,
                next_check: Instant::now() + DEFAULT_CHECK_INTERVAL,
                _com: com,
            })
        }
    }

    fn default_moved(&mut self) -> bool {
        let Some(current) = &self.default_id else { return false };
        if Instant::now() < self.next_check {
            return false;
        }
        self.next_check = Instant::now() + DEFAULT_CHECK_INTERVAL;
        default_device(&self.enumerator).is_ok_and(|(id, _)| id != *current)
    }
}

impl CaptureSource for Loopback {
    fn read(&mut self, timeout: Duration, sink: &mut dyn FnMut(&[f32], u64)) -> Result<Capture> {
        if self.default_moved() {
            return Ok(Capture::DeviceChanged);
        }
        let mut result = Capture::Idle;
        unsafe {
            if WaitForSingleObject(*self.ready, timeout.as_millis() as u32) != WAIT_OBJECT_0 {
                // Fails if the device vanished without signalling.
                self.capture.GetNextPacketSize()?;
                return Ok(Capture::Idle);
            }
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                let mut position = 0u64;
                self.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    None,
                    Some(&mut position),
                )?;
                let (now, counter) = (now_us(), counter_100ns(self.frequency));
                // Waiting in the device's buffer is part of the latency, so the time the sound
                // was captured counts, not the time it is read. The first frame is at least as
                // old as the packet is long. Where the timestamp says it is older, it was read
                // late. Some loopback drivers stamp the end of the packet instead (one packet
                // in the future), which leaves the packet's length as the estimate.
                let reliable = flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0;
                let duration_us = frames as u64 * 1_000_000 / SAMPLE_RATE as u64;
                let at_least = now.saturating_sub(duration_us);
                let captured = captured_at(now, counter, position)
                    .filter(|_| reliable)
                    .map_or(at_least, |stamped| stamped.min(at_least));
                let samples = frames as usize * CHANNELS;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    self.silence.resize(samples, 0.0);
                    sink(&self.silence, captured);
                } else {
                    sink(std::slice::from_raw_parts(data as *const f32, samples), captured);
                }
                self.capture.ReleaseBuffer(frames)?;
                result = Capture::Audio;
            }
        }
        Ok(result)
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

/// When the first frame of a packet was captured, on the clock of [`now_us`], from the
/// performance counter position WASAPI gives (100 ns units) and the counter now, read
/// together with `now_us`. `None` where the position cannot be right.
fn captured_at(now_us: u64, counter_now_100ns: u64, position_100ns: u64) -> Option<u64> {
    let age_us = counter_now_100ns.checked_sub(position_100ns)? / 10;
    // Anything older would long since have overflowed the device's buffer.
    if position_100ns == 0 || age_us > 1_000_000 {
        return None;
    }
    now_us.checked_sub(age_us)
}

/// The performance counter now, in 100 ns units.
fn counter_100ns(frequency: i64) -> u64 {
    let mut count = 0;
    // Cannot fail since Windows XP.
    let _ = unsafe { QueryPerformanceCounter(&mut count) };
    (count as i128 * 10_000_000 / frequency.max(1) as i128) as u64
}

#[cfg(test)]
mod tests {
    use super::captured_at;

    #[test]
    fn capture_time_is_how_long_ago_the_counter_says() {
        // 25 ms before the counter read now.
        assert_eq!(captured_at(1_000_000, 90_000_000, 89_750_000), Some(975_000));
    }

    #[test]
    fn impossible_positions_are_not_believed() {
        assert_eq!(captured_at(1_000_000, 90_000_000, 0), None, "not given");
        assert_eq!(captured_at(1_000_000, 90_000_000, 90_100_000), None, "in the future");
        assert_eq!(captured_at(1_000_000, 90_000_000, 70_000_000), None, "two seconds old");
        assert_eq!(captured_at(10_000, 90_000_000, 89_750_000), None, "before the clock began");
    }
}
