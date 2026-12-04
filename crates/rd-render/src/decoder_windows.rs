//! Windows Media Foundation D3D11VA Zero-Copy Hardware Video Decoder (H.264 / HEVC / AV1).

use anyhow::{anyhow, Context, Result};
use rd_core::{CodecProfile, SurfaceFormat, VideoCodec};
use std::mem::ManuallyDrop;
use std::ptr;
use tracing::{debug, info};
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMF2DBuffer, IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType,
    IMFSample, IMFTransform, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFShutdown, MFStartup, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_NV12, CODECAPI_AVLowLatencyMode, MFT_CATEGORY_VIDEO_DECODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC, MF_VERSION,
    MFMediaType_Video, MFSTARTUP_NOSOCKET,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL};

const MF_VIDEO_FORMAT_AV1_GUID: GUID = GUID::from_u128(0x31305641_0000_0010_8000_00aa00389b71);

fn subtype_for_codec(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MF_VIDEO_FORMAT_AV1_GUID,
    }
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn unpack_u32_pair(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, (v & 0xFFFF_FFFF) as u32)
}

fn variant_bool(v: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: if v { VARIANT_TRUE } else { VARIANT_FALSE },
                },
            }),
        },
    }
}

struct ComMfGuard {
    com_init: bool,
    mf_init: bool,
}

impl ComMfGuard {
    fn new() -> Result<Self> {
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_init = com_hr.is_ok();
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.context("MFStartup failed")?;
        Ok(Self { com_init, mf_init: true })
    }
}

impl Drop for ComMfGuard {
    fn drop(&mut self) {
        if self.mf_init {
            unsafe { let _ = MFShutdown(); }
        }
        if self.com_init {
            unsafe { CoUninitialize(); }
        }
    }
}

fn activate_friendly_name(act: &IMFActivate) -> String {
    unsafe {
        let mut pstr = PWSTR::null();
        let mut cch = 0u32;
        if act
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pstr, &mut cch)
            .is_ok()
            && !pstr.is_null()
        {
            let slice = std::slice::from_raw_parts(pstr.0, cch as usize);
            let s = String::from_utf16_lossy(slice);
            CoTaskMemFree(Some(pstr.0 as _));
            return s;
        }
    }
    "MediaFoundation Decoder MFT".to_string()
}

fn enumerate_decoder_activates(codec: VideoCodec) -> Vec<(IMFActivate, String)> {
    let in_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype_for_codec(codec),
    };
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };

    let mut result = Vec::new();
    let mut seen_names = std::collections::HashSet::new();

    // Prefer synchronous MFTs first (e.g. Microsoft H264/HEVC/AV1 Video Decoder MFT, which
    // support D3D11VA zero-copy synchronously without IMFMediaEventGenerator Async locking),
    // then include additional hardware MFTs as secondary candidates.
    for flags in [
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
    ] {
        let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
        let mut count = 0u32;
        let ok = unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                Some(&in_info),
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
        };
        if ok.is_ok() && !activates_ptr.is_null() && count > 0 {
            let slice = unsafe { std::slice::from_raw_parts(activates_ptr, count as usize) };
            for item in slice {
                if let Some(act) = item.as_ref() {
                    let name = activate_friendly_name(act);
                    if seen_names.insert(name.clone()) {
                        result.push((act.clone(), name));
                    }
                }
            }
            unsafe {
                for item in std::slice::from_raw_parts_mut(activates_ptr, count as usize) {
                    drop(item.take());
                }
                CoTaskMemFree(Some(activates_ptr as _));
            }
        }
    }
    result
}

pub fn probe_decode_capabilities() -> Vec<CodecProfile> {
    let Ok(_guard) = ComMfGuard::new() else {
        return vec![CodecProfile {
            codec: VideoCodec::H264,
            profile: "main".into(),
            width: 1920,
            height: 1080,
            fps: 60,
            surface: SurfaceFormat::Nv12,
            hardware: false,
        }];
    };

    let probe_codec = |codec: VideoCodec| -> Option<bool> {
        for (act, _name) in enumerate_decoder_activates(codec) {
            if let Ok(mft) = unsafe { act.ActivateObject::<IMFTransform>() } {
                let d3d_aware = unsafe { mft.GetAttributes() }
                    .ok()
                    .and_then(|a| unsafe { a.GetUINT32(&MF_SA_D3D11_AWARE) }.ok())
                    .unwrap_or(0)
                    != 0;
                let _ = unsafe { act.ShutdownObject() };
                return Some(d3d_aware);
            }
        }
        None
    };

    let mut profiles = Vec::new();
    if let Some(hw) = probe_codec(VideoCodec::H264) {
        for (w, h, fps) in [
            (1920, 1080, 60),
            (2560, 1440, 60),
            (2560, 1440, 144),
            (3840, 2160, 60),
        ] {
            profiles.push(CodecProfile {
                codec: VideoCodec::H264,
                profile: "high".into(),
                width: w,
                height: h,
                fps,
                surface: SurfaceFormat::Nv12,
                hardware: hw,
            });
        }
    }
    if let Some(hw) = probe_codec(VideoCodec::Hevc) {
        for (w, h, fps) in [
            (1920, 1080, 60),
            (2560, 1440, 60),
            (2560, 1440, 144),
            (3840, 2160, 60),
            (3840, 2160, 120),
        ] {
            profiles.push(CodecProfile {
                codec: VideoCodec::Hevc,
                profile: "main".into(),
                width: w,
                height: h,
                fps,
                surface: SurfaceFormat::Nv12,
                hardware: hw,
            });
        }
    }
    if let Some(hw) = probe_codec(VideoCodec::Av1) {
        for (w, h, fps) in [(1920, 1080, 60), (3840, 2160, 60)] {
            profiles.push(CodecProfile {
                codec: VideoCodec::Av1,
                profile: "main".into(),
                width: w,
                height: h,
                fps,
                surface: SurfaceFormat::Nv12,
                hardware: hw,
            });
        }
    }
    profiles
}

pub struct DecodedGpuFrame {
    pub nv12_texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub zero_copy_gpu: bool,
}

pub struct MfHardwareDecoder {
    _guard: ComMfGuard,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    _d3d_manager: IMFDXGIDeviceManager,
    mft: IMFTransform,
    activate: IMFActivate,
    codec: VideoCodec,
    decoder_name: String,
    d3d11_bound: bool,
    provides_samples: bool,
    coded_width: u32,
    coded_height: u32,
    display_width: u32,
    display_height: u32,
    output_nv12: Option<ID3D11Texture2D>,
    output_nv12_dims: (u32, u32),
    sample_index: u64,
    cpu_upload_scratch: Vec<u8>,
}

impl MfHardwareDecoder {
    pub fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        codec: VideoCodec,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        match Self::new_with_mode(device.clone(), context.clone(), codec, width, height, true) {
            Ok(dec) => Ok(dec),
            Err(hw_err) => {
                debug!(
                    ?codec,
                    error = %hw_err,
                    "D3D11VA hardware decoder init failed; retrying in software NV12 mode"
                );
                Self::new_with_mode(device, context, codec, width, height, false)
            }
        }
    }

    pub fn new_software(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        codec: VideoCodec,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        Self::new_with_mode(device, context, codec, width, height, false)
    }

    fn new_with_mode(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        codec: VideoCodec,
        width: u32,
        height: u32,
        allow_d3d11va: bool,
    ) -> Result<Self> {
        let guard = ComMfGuard::new()?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe { let _ = mt.SetMultithreadProtected(true); }
        }

        let mut reset_token = 0u32;
        let mut d3d_manager: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut d3d_manager) }?;
        let d3d_manager = d3d_manager.ok_or_else(|| anyhow!("null IMFDXGIDeviceManager"))?;
        unsafe { d3d_manager.ResetDevice(&device, reset_token) }?;

        let candidates = enumerate_decoder_activates(codec);
        if candidates.is_empty() {
            return Err(anyhow!("未注册 {codec:?} Media Foundation 解码器"));
        }

        let w = (width & !1).max(2);
        let h = (height & !1).max(2);
        let mut last_err: Option<anyhow::Error> = None;

        for (act, raw_name) in candidates {
            let mft = match unsafe { act.ActivateObject::<IMFTransform>() } {
                Ok(m) => m,
                Err(err) => {
                    last_err = Some(anyhow!("ActivateObject({raw_name}) failed: {err}"));
                    continue;
                }
            };

            let attrs_opt = unsafe { mft.GetAttributes() }.ok();
            let is_async = attrs_opt
                .as_ref()
                .and_then(|a| unsafe { a.GetUINT32(&MF_TRANSFORM_ASYNC) }.ok())
                .unwrap_or(0)
                != 0;
            if is_async {
                debug!(
                    decoder = %raw_name,
                    "skipping Async MF decoder MFT (synchronous decoder loop requires sync MFT)"
                );
                let _ = unsafe { act.ShutdownObject() };
                continue;
            }

            let d3d_aware = attrs_opt
                .as_ref()
                .and_then(|a| unsafe { a.GetUINT32(&MF_SA_D3D11_AWARE) }.ok())
                .unwrap_or(0)
                != 0;

            if let Some(attrs) = attrs_opt.as_ref() {
                unsafe {
                    let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                    let _ = attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 1);
                }
            }
            if let Ok(api) = mft.cast::<ICodecAPI>() {
                unsafe { let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &variant_bool(true)); }
            }

            let d3d11_bound = if allow_d3d11va && d3d_aware {
                match d3d_manager.cast::<windows::core::IUnknown>() {
                    Ok(mgr_unk) => unsafe {
                        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_unk.as_raw() as usize)
                    }
                    .is_ok(),
                    Err(_) => false,
                }
            } else {
                false
            };

            if let Err(err) = Self::configure_input_type(&mft, codec, w, h) {
                last_err = Some(anyhow!("{raw_name} SetInputType failed: {err}"));
                let _ = unsafe { act.ShutdownObject() };
                continue;
            }
            let (coded_w, coded_h) = match Self::configure_nv12_output_type(&mft, w, h) {
                Ok(dims) => dims,
                Err(err) => {
                    last_err = Some(anyhow!("{raw_name} SetOutputType(NV12) failed: {err}"));
                    let _ = unsafe { act.ShutdownObject() };
                    continue;
                }
            };

            let out_info = unsafe { mft.GetOutputStreamInfo(0) }.unwrap_or_default();
            let provides_samples =
                (out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;

            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }

            let decoder_name = if d3d11_bound {
                format!("{raw_name} (D3D11VA)")
            } else {
                format!("{raw_name} (SW)")
            };

            info!(
                ?codec,
                decoder = %decoder_name,
                d3d11_bound,
                width = w,
                height = h,
                "MF decoder initialized"
            );

            return Ok(Self {
                _guard: guard,
                device,
                context,
                _d3d_manager: d3d_manager,
                mft,
                activate: act,
                codec,
                decoder_name,
                d3d11_bound,
                provides_samples,
                coded_width: coded_w,
                coded_height: coded_h,
                display_width: w,
                display_height: h,
                output_nv12: None,
                output_nv12_dims: (0, 0),
                sample_index: 0,
                cpu_upload_scratch: Vec::new(),
            });
        }

        Err(anyhow!(
            "激活解码器失败 {codec:?} (allow_d3d11va={allow_d3d11va}): {last_err:?}"
        ))
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn decoder_name(&self) -> &str {
        &self.decoder_name
    }

    pub fn is_d3d11va(&self) -> bool {
        self.d3d11_bound
    }

    fn configure_input_type(mft: &IMFTransform, codec: VideoCodec, width: u32, height: u32) -> Result<()> {
        let in_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
        unsafe {
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &subtype_for_codec(codec))?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(60, 1))?;
            mft.SetInputType(0, &in_type, 0)?;
        }
        Ok(())
    }

    fn configure_nv12_output_type(
        mft: &IMFTransform,
        fallback_w: u32,
        fallback_h: u32,
    ) -> Result<(u32, u32)> {
        for idx in 0..32u32 {
            let Ok(avail) = (unsafe { mft.GetOutputAvailableType(0, idx) }) else {
                break;
            };
            let Ok(sub) = (unsafe { avail.GetGUID(&MF_MT_SUBTYPE) }) else {
                continue;
            };
            if sub == MFVideoFormat_NV12 {
                unsafe { mft.SetOutputType(0, &avail, 0)?; }
                let (cw, ch) = unsafe { avail.GetUINT64(&MF_MT_FRAME_SIZE) }
                    .map(unpack_u32_pair)
                    .unwrap_or((fallback_w, fallback_h));
                return Ok((cw.max(2), ch.max(2)));
            }
        }
        let out_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
        unsafe {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(fallback_w, fallback_h))?;
            mft.SetOutputType(0, &out_type, 0)?;
        }
        Ok((fallback_w, fallback_h))
    }

    fn ensure_output_nv12_texture(&mut self, w: u32, h: u32) -> Result<ID3D11Texture2D> {
        let ew = (w & !1).max(2);
        let eh = (h & !1).max(2);
        if let Some(tex) = &self.output_nv12 {
            if self.output_nv12_dims == (ew, eh) {
                return Ok(tex.clone());
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: ew,
            Height: eh,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut tex = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex))?; }
        let tex = tex.ok_or_else(|| anyhow!("null NV12 SRV target"))?;
        self.output_nv12 = Some(tex.clone());
        self.output_nv12_dims = (ew, eh);
        Ok(tex)
    }

    pub fn flush(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
    }

    pub fn decode(
        &mut self,
        annex_b: &[u8],
        display_w: u32,
        display_h: u32,
    ) -> Result<Option<DecodedGpuFrame>> {
        if annex_b.is_empty() {
            return Ok(None);
        }
        if display_w >= 2 && display_h >= 2 {
            self.display_width = display_w;
            self.display_height = display_h;
        }

        let sample: IMFSample = unsafe { MFCreateSample() }?;
        let buf = unsafe { MFCreateMemoryBuffer(annex_b.len() as u32) }?;
        unsafe {
            let mut ptr_buf = ptr::null_mut();
            let mut max_len = 0u32;
            let mut cur_len = 0u32;
            buf.Lock(&mut ptr_buf, Some(&mut max_len), Some(&mut cur_len))?;
            ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr_buf, annex_b.len());
            buf.Unlock()?;
            buf.SetCurrentLength(annex_b.len() as u32)?;
            sample.AddBuffer(&buf)?;
            let dur_100ns = 166_667i64;
            let ts_100ns = (self.sample_index as i64) * dur_100ns;
            self.sample_index = self.sample_index.wrapping_add(1);
            sample.SetSampleTime(ts_100ns)?;
            sample.SetSampleDuration(dur_100ns)?;
        }

        let input_res = unsafe { self.mft.ProcessInput(0, &sample, 0) };
        if let Err(err) = input_res {
            let _ = self.drain_latest_output()?;
            unsafe { self.mft.ProcessInput(0, &sample, 0) }
                .with_context(|| format!("decoder ProcessInput failed ({err})"))?;
        }

        self.drain_latest_output()
    }

    fn drain_latest_output(&mut self) -> Result<Option<DecodedGpuFrame>> {
        let mut latest: Option<DecodedGpuFrame> = None;
        for _ in 0..8 {
            let out_sample = if self.provides_samples {
                None
            } else {
                let s: IMFSample = unsafe { MFCreateSample() }?;
                let out_info = unsafe { self.mft.GetOutputStreamInfo(0) }.unwrap_or_default();
                let need_bytes = (out_info.cbSize as usize)
                    .max((self.coded_width as usize) * (self.coded_height as usize) * 3 / 2);
                let b = unsafe { MFCreateMemoryBuffer(need_bytes as u32) }?;
                unsafe { s.AddBuffer(&b)? };
                Some(s)
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(out_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let hr = unsafe { self.mft.ProcessOutput(0, &mut out_buf, &mut status) };
            let sample_out = unsafe { ManuallyDrop::take(&mut out_buf[0].pSample) };
            let _events_out = unsafe { ManuallyDrop::take(&mut out_buf[0].pEvents) };

            match hr {
                Ok(()) => {
                    if let Some(s) = sample_out {
                        latest = Some(self.extract_sample_to_gpu(&s)?);
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let (cw, ch) = Self::configure_nv12_output_type(
                        &self.mft,
                        self.display_width,
                        self.display_height,
                    )?;
                    self.coded_width = cw;
                    self.coded_height = ch;
                    let out_info = unsafe { self.mft.GetOutputStreamInfo(0) }.unwrap_or_default();
                    self.provides_samples =
                        (out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
                    debug!(coded_w = cw, coded_h = ch, "MF decoder stream change renegotiated");
                    continue;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) => return Err(anyhow!("decoder ProcessOutput failed: {e}")),
            }
        }
        Ok(latest)
    }

    fn extract_sample_to_gpu(&mut self, sample: &IMFSample) -> Result<DecodedGpuFrame> {
        let buf = unsafe { sample.GetBufferByIndex(0) }?;
        if let Ok(dxgi_buf) = buf.cast::<IMFDXGIBuffer>() {
            let mut raw_tex: *mut std::ffi::c_void = ptr::null_mut();
            unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_tex)?; }
            if raw_tex.is_null() {
                return Err(anyhow!("IMFDXGIBuffer::GetResource returned null"));
            }
            let src_tex: ID3D11Texture2D = unsafe { ID3D11Texture2D::from_raw(raw_tex) };
            let subresource = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { src_tex.GetDesc(&mut src_desc) };

            let vis_w = self.display_width.min(src_desc.Width).max(2) & !1;
            let vis_h = self.display_height.min(src_desc.Height).max(2) & !1;
            // Allocate output NV12 at full coded surface size and copy the full subresource (pSrcBox = None):
            // Intel/AMD D3D11 drivers can silently drop sub-box CopySubresourceRegion on planar NV12 decoder arrays.
            // Nv12Bt709CasPipeline crops strictly to (vis_w, vis_h) inside the HLSL pixel shader.
            let dst_tex = self.ensure_output_nv12_texture(src_desc.Width, src_desc.Height)?;
            unsafe {
                self.context
                    .CopySubresourceRegion(&dst_tex, 0, 0, 0, 0, &src_tex, subresource, None);
            }
            return Ok(DecodedGpuFrame {
                nv12_texture: dst_tex,
                width: vis_w,
                height: vis_h,
                zero_copy_gpu: true,
            });
        }

        let vis_w = self.display_width.min(self.coded_width).max(2) & !1;
        let vis_h = self.display_height.min(self.coded_height).max(2) & !1;
        let dst_tex = self.ensure_output_nv12_texture(vis_w, vis_h)?;
        let tight_bytes = (vis_w as usize) * (vis_h as usize) * 3 / 2;
        if self.cpu_upload_scratch.len() != tight_bytes {
            self.cpu_upload_scratch.resize(tight_bytes, 128);
        }

        if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
            let mut scanline0 = ptr::null_mut();
            let mut pitch = 0i32;
            unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch)? };
            let stride = pitch.unsigned_abs() as usize;
            let src_h = self.coded_height.max(vis_h) as usize;
            unsafe {
                for y in 0..vis_h as usize {
                    ptr::copy_nonoverlapping(
                        scanline0.add(y * stride),
                        self.cpu_upload_scratch.as_mut_ptr().add(y * vis_w as usize),
                        vis_w as usize,
                    );
                }
                let uv_src = scanline0.add(src_h * stride);
                let uv_dst = self.cpu_upload_scratch.as_mut_ptr().add((vis_w as usize) * (vis_h as usize));
                for y in 0..(vis_h as usize / 2) {
                    ptr::copy_nonoverlapping(
                        uv_src.add(y * stride),
                        uv_dst.add(y * vis_w as usize),
                        vis_w as usize,
                    );
                }
                let _ = buf2d.Unlock2D();
            }
        } else {
            let mut ptr_buf = ptr::null_mut();
            let mut max_len = 0u32;
            let mut cur_len = 0u32;
            unsafe { buf.Lock(&mut ptr_buf, Some(&mut max_len), Some(&mut cur_len))? };
            let avail = cur_len as usize;
            let src_stride = self.coded_width.max(vis_w) as usize;
            let src_h = self.coded_height.max(vis_h) as usize;
            unsafe {
                if avail >= src_stride * src_h * 3 / 2 {
                    for y in 0..vis_h as usize {
                        ptr::copy_nonoverlapping(
                            ptr_buf.add(y * src_stride),
                            self.cpu_upload_scratch.as_mut_ptr().add(y * vis_w as usize),
                            vis_w as usize,
                        );
                    }
                    let uv_src = ptr_buf.add(src_h * src_stride);
                    let uv_dst = self.cpu_upload_scratch.as_mut_ptr().add((vis_w as usize) * (vis_h as usize));
                    for y in 0..(vis_h as usize / 2) {
                        ptr::copy_nonoverlapping(
                            uv_src.add(y * src_stride),
                            uv_dst.add(y * vis_w as usize),
                            vis_w as usize,
                        );
                    }
                } else {
                    ptr::copy_nonoverlapping(ptr_buf, self.cpu_upload_scratch.as_mut_ptr(), avail.min(tight_bytes));
                }
                let _ = buf.Unlock();
            }
        }

        unsafe {
            self.context.UpdateSubresource(
                &dst_tex,
                0,
                None,
                self.cpu_upload_scratch.as_ptr() as _,
                vis_w,
                0,
            );
        }
        Ok(DecodedGpuFrame {
            nv12_texture: dst_tex,
            width: vis_w,
            height: vis_h,
            zero_copy_gpu: false,
        })
    }
}

impl Drop for MfHardwareDecoder {
    fn drop(&mut self) {
        unsafe { let _ = self.activate.ShutdownObject(); }
    }
}
