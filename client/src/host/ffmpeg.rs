//! FFmpeg hardware HEVC on the selected device. One frame in flight bounds latency and keeps
//! the capture texture ring from being reused while the encoder still reads a surface.

use super::encoder::{EncStats, Encoded, Output};
use anyhow::{anyhow, bail, Result};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

extern "C" {
    fn uulan_ff_open(
        device: *mut c_void,
        vendor: u32,
        width: c_int,
        height: c_int,
        fps: c_int,
        kbps: c_int,
        adapter: c_int,
        actual_vendor: *mut u32,
        name: *mut c_char,
        name_size: usize,
        error: *mut c_char,
        error_size: usize,
    ) -> *mut c_void;
    fn uulan_ff_close(encoder: *mut c_void);
    fn uulan_ff_error(encoder: *mut c_void) -> *const c_char;
    fn uulan_ff_set_rate(encoder: *mut c_void, fps: c_int, kbps: c_int) -> c_int;
    fn uulan_ff_send(encoder: *mut c_void, texture: *mut c_void, pts: i64, key: c_int) -> c_int;
    fn uulan_ff_receive(encoder: *mut c_void, data: *mut *const u8, size: *mut c_int, pts: *mut i64, key: *mut c_int) -> c_int;
}

struct Codec(*mut c_void);
// The codec moves to the worker. All subsequent FFmpeg calls happen on that thread.
unsafe impl Send for Codec {}

impl Drop for Codec {
    fn drop(&mut self) {
        unsafe { uulan_ff_close(self.0) }
    }
}

impl Codec {
    fn check(&self, result: c_int) -> Result<c_int> {
        if result < 0 {
            bail!(
                "FFmpeg: {}",
                unsafe { CStr::from_ptr(uulan_ff_error(self.0)) }.to_string_lossy()
            );
        }
        Ok(result)
    }

    fn encode(&self, job: &Job, pts: i64, key: bool, shared: &Shared) -> Result<Option<(Vec<u8>, bool)>> {
        unsafe {
            self.check(uulan_ff_send(self.0, job.texture.as_raw(), pts, key as c_int))?;
            let started = Instant::now();
            loop {
                let mut data = std::ptr::null();
                let mut size = 0;
                let mut packet_pts = 0;
                let mut packet_key = 0;
                let result = self.check(uulan_ff_receive(
                    self.0,
                    &mut data,
                    &mut size,
                    &mut packet_pts,
                    &mut packet_key,
                ))?;
                if result == 1 {
                    if size <= 0 || data.is_null() || packet_pts != pts {
                        bail!("FFmpeg returned an invalid access unit or timestamp");
                    }
                    let bytes = std::slice::from_raw_parts(data, size as usize).to_vec();
                    return Ok(Some((bytes, packet_key != 0)));
                }
                let state = shared.state.lock().unwrap();
                if state.stop {
                    return Ok(None);
                }
                if started.elapsed() > Duration::from_secs(5) {
                    bail!("FFmpeg hardware encoder output timed out");
                }
                let _ = shared.ready.wait_timeout(state, Duration::from_micros(500)).unwrap();
            }
        }
    }
}

struct Job {
    texture: ID3D11Texture2D,
    capture_us: u64,
}

struct State {
    job: Option<Job>,
    busy: bool,
    stop: bool,
    error: Option<String>,
    rate: (u32, u32),
}

struct Shared {
    state: Mutex<State>,
    ready: Condvar,
    keyframe: AtomicBool,
}

pub struct FfmpegEncoder {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    pub name: String,
}

impl FfmpegEncoder {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: &ID3D11Device,
        vendor: u32,
        selection: &str,
        width: u32,
        height: u32,
        fps: u32,
        kbps: u32,
        next_id: Arc<AtomicU32>,
        out: Output,
        stats: Arc<EncStats>,
    ) -> Result<Self> {
        let (adapter, requested_vendor) = super::gpu::target(selection, device, vendor)?;
        let rate = (fps.max(1), kbps.max(1));
        let mut error = [0 as c_char; 256];
        let mut adapter_name = [0 as c_char; 256];
        let mut actual_vendor = 0;
        let raw = unsafe {
            uulan_ff_open(
                device.as_raw(),
                requested_vendor,
                width as c_int,
                height as c_int,
                rate.0 as c_int,
                rate.1 as c_int,
                adapter,
                &mut actual_vendor,
                adapter_name.as_mut_ptr(),
                adapter_name.len(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if raw.is_null() {
            bail!("FFmpeg: {}", unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy());
        }
        let codec = Codec(raw);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                job: None,
                busy: false,
                stop: false,
                error: None,
                rate,
            }),
            ready: Condvar::new(),
            keyframe: AtomicBool::new(true),
        });
        let gpu_name = unsafe { CStr::from_ptr(adapter_name.as_ptr()) }.to_string_lossy();
        let name = format!("FFmpeg {} (D3D11)", if actual_vendor == 0x1002 { "hevc_amf" } else { "hevc_nvenc" });
        if adapter != -2 {
            super::log(format!("encoder GPU: {gpu_name} (vendor {actual_vendor:04X}), cross-adapter NV12 staging"));
        }
        let worker_shared = shared.clone();
        let worker = thread::Builder::new().name("ffmpeg-encode".into()).spawn(move || {
            let result = run(codec, &worker_shared, rate, next_id, out, stats);
            if let Err(error) = result {
                let message = format!("{error:#}");
                super::log(&message);
                worker_shared.state.lock().unwrap().error = Some(message);
                worker_shared.ready.notify_all();
            }
        })?;
        super::log(format!(
            "encoder: {name} HEVC {width}x{height}@{fps}, {kbps} kbps, GOP 120, VBV 2 Mbit, B=0{}",
            if actual_vendor == 0x1002 {
                ", speed/ultralowlatency, depth 1, up to 64 slices"
            } else {
                ", p1/ull"
            }
        ));
        Ok(Self {
            shared,
            worker: Some(worker),
            name,
        })
    }

    pub fn wait_ready(&self, timeout: Duration) -> bool {
        let state = self.shared.state.lock().unwrap();
        let (state, _) = self
            .shared
            .ready
            .wait_timeout_while(state, timeout, |s| s.busy && s.error.is_none())
            .unwrap();
        !state.busy || state.error.is_some()
    }

    pub fn request_keyframe(&self) {
        self.shared.keyframe.store(true, Relaxed);
    }

    pub fn set_rate(&self, fps: u32, kbps: u32) {
        self.shared.state.lock().unwrap().rate = (fps.max(1), kbps.max(1));
    }

    pub fn submit(&self, texture: &ID3D11Texture2D, capture_us: u64) -> Result<()> {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(error) = &state.error {
            return Err(anyhow!("{error}"));
        }
        if state.busy || state.stop {
            bail!("FFmpeg encoder is busy or stopping");
        }
        state.busy = true;
        state.job = Some(Job {
            texture: texture.clone(),
            capture_us,
        });
        self.shared.ready.notify_all();
        Ok(())
    }
}

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().stop = true;
        self.shared.ready.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run(
    codec: Codec,
    shared: &Shared,
    mut rate: (u32, u32),
    next_id: Arc<AtomicU32>,
    out: Output,
    stats: Arc<EncStats>,
) -> Result<()> {
    let mut last_pts = -1;
    loop {
        let mut state = shared.state.lock().unwrap();
        while state.job.is_none() && !state.stop {
            state = shared.ready.wait(state).unwrap();
        }
        if state.stop {
            return Ok(());
        }
        let job = state.job.take().unwrap();
        let target_rate = state.rate;
        drop(state);
        if target_rate != rate {
            unsafe {
                codec.check(uulan_ff_set_rate(codec.0, target_rate.0 as c_int, target_rate.1 as c_int))?;
            }
            rate = target_rate;
            shared.keyframe.store(true, Relaxed);
        }
        let pts = (job.capture_us.min(i64::MAX as u64 - 1) as i64).max(last_pts + 1);
        last_pts = pts;
        let started = crate::net::now_us();
        let key = shared.keyframe.swap(false, Relaxed);
        let Some((data, key)) = codec.encode(&job, pts, key, shared)? else {
            return Ok(());
        };
        if shared.state.lock().unwrap().stop {
            return Ok(());
        }
        stats.frames.fetch_add(1, Relaxed);
        stats.keyframes.fetch_add(key as u64, Relaxed);
        stats
            .encode_us_sum
            .fetch_add(crate::net::now_us().saturating_sub(started), Relaxed);
        out(Encoded {
            data,
            key,
            capture_us: job.capture_us,
            id: next_id.fetch_add(1, Relaxed),
        });
        shared.state.lock().unwrap().busy = false;
        shared.ready.notify_all();
    }
}
