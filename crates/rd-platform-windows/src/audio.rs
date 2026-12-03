//! WASAPI Loopback capture (system audio) & shared-mode playback outputting/accepting
//! normalized 48 kHz stereo `f32` interleaved PCM frames.

use rd_core::{RdError, Result};

pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const TARGET_CHANNELS: u16 = 2;

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use std::ptr;
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
        IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
    use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };

    const WAVE_FORMAT_PCM_TAG: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;

    #[derive(Clone, Copy, Debug)]
    enum SampleEncoding {
        F32,
        I16,
    }

    #[derive(Clone, Copy, Debug)]
    struct MixFormatInfo {
        sample_rate: u32,
        channels: u16,
        encoding: SampleEncoding,
        block_align: usize,
    }

    fn inspect_wave_format(fmt: *const WAVEFORMATEX) -> Result<MixFormatInfo> {
        unsafe {
            let wf = ptr::read_unaligned(fmt);
            let tag = wf.wFormatTag;
            let bits = wf.wBitsPerSample;
            let encoding = if tag == WAVE_FORMAT_IEEE_FLOAT_TAG {
                SampleEncoding::F32
            } else if tag == WAVE_FORMAT_PCM_TAG && bits == 16 {
                SampleEncoding::I16
            } else if tag == WAVE_FORMAT_EXTENSIBLE as u16 {
                let ext = ptr::read_unaligned(fmt as *const WAVEFORMATEXTENSIBLE);
                let sub = ext.SubFormat;
                if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                    SampleEncoding::F32
                } else if bits == 16 {
                    SampleEncoding::I16
                } else {
                    SampleEncoding::F32
                }
            } else {
                return Err(RdError::Audio(format!(
                    "不支持的 WASAPI 混音格式 tag={tag}, bits={bits}"
                )));
            };

            Ok(MixFormatInfo {
                sample_rate: wf.nSamplesPerSec.max(8000),
                channels: wf.nChannels.max(1),
                encoding,
                block_align: wf.nBlockAlign.max(2) as usize,
            })
        }
    }

    fn decode_to_stereo_f32(raw: &[u8], frames: usize, fmt: MixFormatInfo) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * 2);
        let ch = fmt.channels as usize;
        for f in 0..frames {
            let base = f * fmt.block_align;
            let sample_at = |c: usize| -> f32 {
                let c_idx = c.min(ch - 1);
                match fmt.encoding {
                    SampleEncoding::F32 => {
                        let off = base + c_idx * 4;
                        if off + 4 <= raw.len() {
                            f32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]])
                        } else {
                            0.0
                        }
                    }
                    SampleEncoding::I16 => {
                        let off = base + c_idx * 2;
                        if off + 2 <= raw.len() {
                            i16::from_le_bytes([raw[off], raw[off + 1]]) as f32 / 32768.0
                        } else {
                            0.0
                        }
                    }
                }
            };
            let left = sample_at(0);
            let right = if ch >= 2 { sample_at(1) } else { left };
            out.push(left);
            out.push(right);
        }
        out
    }

    pub fn resample_stereo_f32(input: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
        if src_rate == dst_rate || input.len() < 2 {
            return input.to_vec();
        }
        let src_frames = input.len() / 2;
        let dst_frames = ((src_frames as u64 * dst_rate as u64) / src_rate as u64).max(1) as usize;
        let mut out = Vec::with_capacity(dst_frames * 2);
        let ratio = src_rate as f64 / dst_rate as f64;
        for i in 0..dst_frames {
            let pos = i as f64 * ratio;
            let idx0 = (pos.floor() as usize).min(src_frames.saturating_sub(1));
            let idx1 = (idx0 + 1).min(src_frames.saturating_sub(1));
            let frac = (pos - idx0 as f64) as f32;
            let l0 = input[idx0 * 2];
            let r0 = input[idx0 * 2 + 1];
            let l1 = input[idx1 * 2];
            let r1 = input[idx1 * 2 + 1];
            out.push(l0 + (l1 - l0) * frac);
            out.push(r0 + (r1 - r0) * frac);
        }
        out
    }

    struct ComGuard(bool);
    impl ComGuard {
        fn new() -> Self {
            let ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
            Self(ok)
        }
    }
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    pub struct WasapiLoopbackCapturer {
        _com: ComGuard,
        client: IAudioClient,
        capture: IAudioCaptureClient,
        mix_fmt: MixFormatInfo,
    }

    impl WasapiLoopbackCapturer {
        pub fn new() -> Result<Self> {
            let com = ComGuard::new();
            unsafe {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .map_err(|e| RdError::Audio(format!("创建 MMDeviceEnumerator 失败: {e}")))?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| RdError::Audio(format!("获取默认音频渲染端点失败: {e}")))?;
                let client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| RdError::Audio(format!("激活 IAudioClient 失败: {e}")))?;

                let fmt_ptr = client
                    .GetMixFormat()
                    .map_err(|e| RdError::Audio(format!("GetMixFormat 失败: {e}")))?;
                let mix_fmt = inspect_wave_format(fmt_ptr);
                let buffer_duration = 400_000i64; // 40ms in 100ns units
                let init_res = client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    buffer_duration,
                    0,
                    fmt_ptr,
                    None,
                );
                CoTaskMemFree(Some(fmt_ptr as _));
                init_res.map_err(|e| RdError::Audio(format!("WASAPI Loopback Initialize 失败: {e}")))?;
                let mix_fmt = mix_fmt?;

                let capture: IAudioCaptureClient = client
                    .GetService()
                    .map_err(|e| RdError::Audio(format!("获取 IAudioCaptureClient 失败: {e}")))?;
                client
                    .Start()
                    .map_err(|e| RdError::Audio(format!("启动 WASAPI Loopback 失败: {e}")))?;

                Ok(Self {
                    _com: com,
                    client,
                    capture,
                    mix_fmt,
                })
            }
        }

        /// Reads all currently queued audio converted to 48 kHz stereo `f32`.
        pub fn read_available_48k(&mut self) -> Result<Vec<f32>> {
            let mut accumulated = Vec::new();
            unsafe {
                loop {
                    let packet_len = self
                        .capture
                        .GetNextPacketSize()
                        .map_err(|e| RdError::Audio(format!("GetNextPacketSize 失败: {e}")))?;
                    if packet_len == 0 {
                        break;
                    }
                    let mut data_ptr: *mut u8 = ptr::null_mut();
                    let mut num_frames = 0u32;
                    let mut flags = 0u32;
                    self.capture
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                        .map_err(|e| RdError::Audio(format!("WASAPI GetBuffer 失败: {e}")))?;

                    let frames = num_frames as usize;
                    if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                        let silence_frames = ((frames as u64 * TARGET_SAMPLE_RATE as u64)
                            / self.mix_fmt.sample_rate as u64)
                            as usize;
                        accumulated.resize(accumulated.len() + silence_frames * 2, 0.0);
                    } else {
                        let byte_len = frames * self.mix_fmt.block_align;
                        let slice = std::slice::from_raw_parts(data_ptr, byte_len);
                        let stereo = decode_to_stereo_f32(slice, frames, self.mix_fmt);
                        let resampled = resample_stereo_f32(
                            &stereo,
                            self.mix_fmt.sample_rate,
                            TARGET_SAMPLE_RATE,
                        );
                        accumulated.extend_from_slice(&resampled);
                    }

                    let _ = self.capture.ReleaseBuffer(num_frames);
                }
            }
            Ok(accumulated)
        }
    }

    impl Drop for WasapiLoopbackCapturer {
        fn drop(&mut self) {
            unsafe {
                let _ = self.client.Stop();
            }
        }
    }

    pub struct WasapiPlayer {
        _com: ComGuard,
        client: IAudioClient,
        render: IAudioRenderClient,
        buffer_frames: u32,
        mix_fmt: MixFormatInfo,
    }

    impl WasapiPlayer {
        pub fn new() -> Result<Self> {
            let com = ComGuard::new();
            unsafe {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                        .map_err(|e| RdError::Audio(format!("创建 MMDeviceEnumerator 失败: {e}")))?;
                let device = enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| RdError::Audio(format!("获取默认播放设备失败: {e}")))?;
                let client: IAudioClient = device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| RdError::Audio(format!("激活播放 IAudioClient 失败: {e}")))?;
                let fmt_ptr = client
                    .GetMixFormat()
                    .map_err(|e| RdError::Audio(format!("GetMixFormat 失败: {e}")))?;
                let mix_fmt = inspect_wave_format(fmt_ptr);
                let res = client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    0,
                    600_000, // 60ms buffer
                    0,
                    fmt_ptr,
                    None,
                );
                CoTaskMemFree(Some(fmt_ptr as _));
                res.map_err(|e| RdError::Audio(format!("WASAPI 播放初始化失败: {e}")))?;
                let mix_fmt = mix_fmt?;
                let buffer_frames = client
                    .GetBufferSize()
                    .map_err(|e| RdError::Audio(format!("GetBufferSize 失败: {e}")))?;
                let render: IAudioRenderClient = client
                    .GetService()
                    .map_err(|e| RdError::Audio(format!("获取 IAudioRenderClient 失败: {e}")))?;
                client
                    .Start()
                    .map_err(|e| RdError::Audio(format!("启动 WASAPI 播放失败: {e}")))?;

                Ok(Self {
                    _com: com,
                    client,
                    render,
                    buffer_frames,
                    mix_fmt,
                })
            }
        }

        pub fn write_48k_stereo(&mut self, pcm_48k: &[f32]) -> Result<usize> {
            if pcm_48k.len() < 2 {
                return Ok(0);
            }
            let samples = resample_stereo_f32(pcm_48k, TARGET_SAMPLE_RATE, self.mix_fmt.sample_rate);
            let want_frames = samples.len() / 2;
            unsafe {
                let padding = self
                    .client
                    .GetCurrentPadding()
                    .map_err(|e| RdError::Audio(format!("GetCurrentPadding 失败: {e}")))?;
                let avail = self.buffer_frames.saturating_sub(padding) as usize;
                let write_frames = want_frames.min(avail);
                if write_frames == 0 {
                    return Ok(0);
                }
                let buf_ptr = self
                    .render
                    .GetBuffer(write_frames as u32)
                    .map_err(|e| RdError::Audio(format!("Render GetBuffer 失败: {e}")))?;

                let dst_bytes = std::slice::from_raw_parts_mut(
                    buf_ptr,
                    write_frames * self.mix_fmt.block_align,
                );
                let ch = self.mix_fmt.channels as usize;
                for f in 0..write_frames {
                    let l = samples[f * 2];
                    let r = samples[f * 2 + 1];
                    let base = f * self.mix_fmt.block_align;
                    for c in 0..ch {
                        let val = match c {
                            0 => l,
                            1 => r,
                            _ => 0.0,
                        };
                        match self.mix_fmt.encoding {
                            SampleEncoding::F32 => {
                                let off = base + c * 4;
                                dst_bytes[off..off + 4].copy_from_slice(&val.to_le_bytes());
                            }
                            SampleEncoding::I16 => {
                                let off = base + c * 2;
                                let s = (val.clamp(-1.0, 1.0) * 32767.0) as i16;
                                dst_bytes[off..off + 2].copy_from_slice(&s.to_le_bytes());
                            }
                        }
                    }
                }
                let _ = self.render.ReleaseBuffer(write_frames as u32, 0);
                Ok(write_frames)
            }
        }
    }

    impl Drop for WasapiPlayer {
        fn drop(&mut self) {
            unsafe {
                let _ = self.client.Stop();
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::*;
    pub struct WasapiLoopbackCapturer;
    impl WasapiLoopbackCapturer {
        pub fn new() -> Result<Self> {
            Err(RdError::Audio("WASAPI 仅支持 Windows".into()))
        }
        pub fn read_available_48k(&mut self) -> Result<Vec<f32>> {
            Ok(Vec::new())
        }
    }
    pub struct WasapiPlayer;
    impl WasapiPlayer {
        pub fn new() -> Result<Self> {
            Err(RdError::Audio("WASAPI 仅支持 Windows".into()))
        }
        pub fn write_48k_stereo(&mut self, _pcm_48k: &[f32]) -> Result<usize> {
            Ok(0)
        }
    }
}

pub use imp::{WasapiLoopbackCapturer, WasapiPlayer};
