//! System audio (WASAPI loopback of the default output device) to Opus.
//! Follows the default device when it changes, like the recorder does.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::Result;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW};

use crate::share::media::{Controls, Media, MediaSink};
use crate::share::opus_enc::{Opus, RATE};

const CHANNELS: u16 = 2;
const FRAME_BYTES: usize = 4; // 16-bit stereo

/// Keeps the Opus stream continuous in real time: loopback delivers nothing
/// while the PC is silent, so silence is filled in once we fall this far behind.
const MAX_BEHIND: Duration = Duration::from_millis(60);

struct Clocked {
    opus: Opus,
    start: Instant,
    /// Samples handed to Opus so far.
    pos: u64,
}

impl Clocked {
    fn push(&mut self, pcm: &[f32], sink: &MediaSink) {
        let start = self.start;
        self.opus.push(pcm, |data, samples| {
            let captured = start + Duration::from_micros(samples * 1_000_000 / RATE as u64);
            sink.send(Media::Audio { data, captured, samples });
        });
        self.pos += (pcm.len() / CHANNELS as usize) as u64;
    }

    fn fill_silence(&mut self, sink: &MediaSink) {
        let real = (self.start.elapsed().as_micros() as u64) * RATE as u64 / 1_000_000;
        let behind = MAX_BEHIND.as_micros() as u64 * RATE as u64 / 1_000_000;
        if real > self.pos + behind {
            let n = (real - self.pos) as usize;
            self.push(&vec![0.0f32; n * CHANNELS as usize], sink);
        }
    }
}

pub fn run(kbps: u32, controls: Arc<Controls>, sink: MediaSink, stop: Arc<AtomicBool>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut task_idx = 0u32;
    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(windows::core::w!("Audio"), &mut task_idx).ok() };
    let opus = match Opus::new(kbps) {
        Ok(o) => o,
        Err(e) => {
            controls.set_error(format!("Opus encoder failed: {e}"));
            return;
        }
    };
    let mut clk = Clocked { opus, start: Instant::now(), pos: 0 };
    while !stop.load(Ordering::Relaxed) {
        match session(&mut clk, &sink, &stop) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => crate::log!("System audio: capture stopped ({e}); retrying in 2 s"),
        }
        for _ in 0..20 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
            clk.fill_silence(&sink);
        }
    }
    if let Some(h) = mmcss {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(h);
        }
    }
}

fn endpoint_id(d: &IMMDevice) -> String {
    unsafe {
        match d.GetId() {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

/// Ok(true) = default device changed, start again on the new one.
fn session(clk: &mut Clocked, sink: &MediaSink, stop: &AtomicBool) -> Result<bool> {
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let device_id = endpoint_id(&device);
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let wf = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: CHANNELS,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * FRAME_BYTES as u32,
            nBlockAlign: FRAME_BYTES as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // 100 ms device buffer, polled every 5 ms for low latency.
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, &wf, None)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        crate::log!("System audio: capturing {device_id}");

        let mut last_check = Instant::now();
        let mut pcm: Vec<f32> = Vec::with_capacity(4096);
        let result = (|| -> Result<bool> {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
                if last_check.elapsed() > Duration::from_millis(500) {
                    last_check = Instant::now();
                    let current = devices.GetDefaultAudioEndpoint(eRender, eConsole).ok().map(|d| endpoint_id(&d));
                    if current.is_some() && current.as_deref() != Some(device_id.as_str()) {
                        crate::log!("System audio: default device changed, switching");
                        return Ok(true);
                    }
                }
                loop {
                    let n = cap.GetNextPacketSize()?;
                    if n == 0 {
                        break;
                    }
                    let mut data = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut bflags = 0u32;
                    cap.GetBuffer(&mut data, &mut frames, &mut bflags, None, None)?;
                    let samples = frames as usize * CHANNELS as usize;
                    pcm.clear();
                    if bflags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        pcm.resize(samples, 0.0);
                    } else {
                        let s = std::slice::from_raw_parts(data as *const i16, samples);
                        pcm.extend(s.iter().map(|&x| x as f32 / 32768.0));
                    }
                    cap.ReleaseBuffer(frames)?;
                    clk.push(&pcm, sink);
                }
                clk.fill_silence(sink);
            }
            Ok(false)
        })();
        let _ = client.Stop();
        result
    }
}
