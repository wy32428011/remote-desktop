//! Windows Media Foundation Hardware/Software Video Encoder (H.264 / HEVC / AV1)
//! paired with GPU HLSL BT.709 BGRA -> NV12 conversion.

use anyhow::anyhow;
use bytes::Bytes;
use rd_capture::{CapturedFrame, FrameSurface};
use rd_core::{CodecProfile, RdError, Result, SurfaceFormat, VideoCodec};
use rd_protocol::nal::{H264ParamSetCache, HevcParamSetCache};
use rd_protocol::{VIDEO_FLAG_FULL_RANGE, VIDEO_FLAG_KEYFRAME, VIDEO_FLAG_STILL_REFINE};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::ptr;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Foundation::{RECT, VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_PeakConstrainedVBR,
    eAVEncH264VProfile_High, eAVEncH264VProfile_Main, CLSID_MSH264EncoderMFT, ICodecAPI,
    IMF2DBuffer, IMFActivate, IMFDXGIDeviceManager, IMFMediaEvent, IMFMediaEventGenerator,
    IMFMediaType, IMFSample, IMFTransform, MEError, METransformHaveOutput, METransformNeedInput,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFNominalRange_0_255, MFNominalRange_16_235, MFShutdown, MFStartup, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFVideoPrimaries_BT709, MFVideoTransFunc_709, MFVideoTransferMatrix_BT709,
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_EVENT_FLAG_NO_WAIT, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFMediaType_Video, MFSampleExtension_CleanPoint,
    MFSTARTUP_NOSOCKET,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4};

use crate::hlsl_csc::HlslBt709Converter;
use crate::nv12::bgra_to_nv12_scaled;
use crate::{
    EncodeRequest, EncodedFrame, EncoderConfig, VideoEncoder, LOW_BITRATE_CBR_THRESHOLD_KBPS,
    MAX_VIDEO_BITRATE_KBPS, MIN_VIDEO_BITRATE_KBPS, STILL_REFINE_MIN_BITRATE_KBPS,
};

const MF_VIDEO_FORMAT_AV1_GUID: GUID = GUID::from_u128(0x31305641_0000_0010_8000_00aa00389b71);

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn subtype_for_codec(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MF_VIDEO_FORMAT_AV1_GUID,
    }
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

fn variant_u32(v: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: v },
            }),
        },
    }
}

struct HighResTimerGuard(u32);
impl HighResTimerGuard {
    fn acquire_1ms() -> Self {
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self(1)
    }
}
impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(self.0);
        }
    }
}

#[inline]
fn smart_mft_poll_wait(wait_start: Instant) {
    if wait_start.elapsed() < Duration::from_millis(3) {
        std::thread::yield_now();
    } else {
        std::thread::sleep(Duration::from_millis(1));
    }
}

struct GpuColorConverter {
    device: ID3D11Device,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    nv12_ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    cached_in_view: Option<(usize, ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    ring_idx: usize,
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
}
unsafe impl Send for GpuColorConverter {}

impl GpuColorConverter {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
    ) -> anyhow::Result<Self> {
        let video_device: ID3D11VideoDevice = device.cast()?;
        let video_context: ID3D11VideoContext = context.cast()?;
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: 120, Denominator: 1 },
            InputWidth: src_width,
            InputHeight: src_height,
            OutputFrameRate: DXGI_RATIONAL { Numerator: 120, Denominator: 1 },
            OutputWidth: dst_width,
            OutputHeight: dst_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc)? };
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0)? };

        let nv12_desc = D3D11_TEXTURE2D_DESC {
            Width: dst_width,
            Height: dst_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };

        let mut nv12_ring = Vec::with_capacity(6);
        for _ in 0..6 {
            let mut nv12_tex = None;
            unsafe { device.CreateTexture2D(&nv12_desc, None, Some(&mut nv12_tex))? };
            let nv12_tex = nv12_tex.ok_or_else(|| anyhow!("null NV12 tex"))?;
            let mut output_view = None;
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &nv12_tex,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut output_view),
                )?;
            }
            nv12_ring.push((nv12_tex, output_view.unwrap()));
        }

        Ok(Self {
            device: device.clone(),
            video_device,
            video_context,
            enumerator,
            processor,
            nv12_ring,
            cached_in_view: None,
            ring_idx: 0,
            src_width,
            src_height,
            dst_width,
            dst_height,
        })
    }

    fn get_or_create_input_view(
        &mut self,
        src_tex: &ID3D11Texture2D,
    ) -> anyhow::Result<ID3D11VideoProcessorInputView> {
        let src_ptr = src_tex.as_raw() as usize;
        if let Some((cached_ptr, _, cached_view)) = &self.cached_in_view {
            if *cached_ptr == src_ptr {
                return Ok(cached_view.clone());
            }
        }
        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut in_view = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                src_tex,
                &self.enumerator,
                &in_view_desc,
                Some(&mut in_view),
            )?;
        }
        let in_view = in_view.ok_or_else(|| anyhow!("null input view"))?;
        self.cached_in_view = Some((src_ptr, src_tex.clone(), in_view.clone()));
        Ok(in_view)
    }

    fn convert_bgra_to_nv12(
        &mut self,
        context: &ID3D11DeviceContext,
        src_tex: &ID3D11Texture2D,
    ) -> anyhow::Result<ID3D11Texture2D> {
        let in_view = self.get_or_create_input_view(src_tex)?;
        let slot = self.ring_idx % self.nv12_ring.len();
        self.ring_idx = (self.ring_idx + 1) % self.nv12_ring.len();
        let (nv12_tex, output_view) = &self.nv12_ring[slot];

        let src_rect = RECT { left: 0, top: 0, right: self.src_width as i32, bottom: self.src_height as i32 };
        let dst_rect = RECT { left: 0, top: 0, right: self.dst_width as i32, bottom: self.dst_height as i32 };
        unsafe {
            self.video_context.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&src_rect));
            self.video_context.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dst_rect));
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(in_view)),
                ppFutureSurfaces: ptr::null_mut(),
                ppPastSurfacesRight: ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: ptr::null_mut(),
            }];
            let blt_res = self.video_context.VideoProcessorBlt(&self.processor, output_view, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            blt_res?;
            context.Flush();
        }
        Ok(nv12_tex.clone())
    }
}

struct CpuStagingFallback {
    device: ID3D11Device,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
    is_nv12: bool,
    nv12_buf: Vec<u8>,
}
unsafe impl Send for CpuStagingFallback {}

impl CpuStagingFallback {
    fn new(device: &ID3D11Device, width: u32, height: u32, is_nv12: bool) -> anyhow::Result<Self> {
        let fmt = if is_nv12 { DXGI_FORMAT_NV12 } else { DXGI_FORMAT_B8G8R8A8_UNORM };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: fmt,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut staging = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging))? };
        Ok(Self {
            device: device.clone(),
            staging: staging.ok_or_else(|| anyhow!("staging null"))?,
            width,
            height,
            is_nv12,
            nv12_buf: Vec::new(),
        })
    }

    fn read_nv12(
        &mut self,
        context: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        dst_w: u32,
        dst_h: u32,
    ) -> anyhow::Result<&[u8]> {
        unsafe { context.CopyResource(&self.staging, src); }
        let mut mapped = Default::default();
        unsafe { context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        struct UnmapGuard<'a>(&'a ID3D11DeviceContext, &'a ID3D11Texture2D);
        impl Drop for UnmapGuard<'_> {
            fn drop(&mut self) {
                unsafe { self.0.Unmap(self.1, 0) };
            }
        }
        let _guard = UnmapGuard(context, &self.staging);

        let w = (self.width & !1) as usize;
        let h = (self.height & !1) as usize;
        let pitch = mapped.RowPitch as usize;
        let base = mapped.pData as *const u8;

        if self.is_nv12 {
            let total = w * h * 3 / 2;
            self.nv12_buf.resize(total, 0);
            for r in 0..(h + h / 2) {
                let src_row = unsafe { std::slice::from_raw_parts(base.add(r * pitch), w) };
                self.nv12_buf[r * w..(r + 1) * w].copy_from_slice(src_row);
            }
        } else {
            let bgra = unsafe { std::slice::from_raw_parts(base, pitch * self.height as usize) };
            bgra_to_nv12_scaled(
                bgra,
                pitch,
                w,
                h,
                (dst_w & !1) as usize,
                (dst_h & !1) as usize,
                &mut self.nv12_buf,
            );
        }
        Ok(&self.nv12_buf)
    }
}

struct PendingMftOutput {
    data: Vec<u8>,
    clean_point: bool,
    capture_ts_us: u64,
    still_refine: bool,
}

struct MftBackend {
    name: String,
    codec: VideoCodec,
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    need_input_count: usize,
    codec_api: Option<ICodecAPI>,
    d3d_manager: Option<IMFDXGIDeviceManager>,
    d3d_device_ptr: usize,
    mft_provides_samples: bool,
    output_buf_size: u32,
    sample_index: u64,
    last_input_ts_us: Option<u64>,
    current_pts_100ns: i64,
    in_flight_meta: VecDeque<(u64, bool)>,
    pending_outputs: VecDeque<PendingMftOutput>,
}
unsafe impl Send for MftBackend {}

pub struct MfVideoEncoder {
    config: EncoderConfig,
    backend: Option<MftBackend>,
    hlsl_converter: Option<HlslBt709Converter>,
    gpu_converter: Option<GpuColorConverter>,
    cpu_bgra_upload: Option<(ID3D11Device, ID3D11Texture2D, u32, u32)>,
    cpu_staging: Option<CpuStagingFallback>,
    h264_cache: H264ParamSetCache,
    hevc_cache: HevcParamSetCache,
    com_initialized: bool,
    mf_started: bool,
    allow_hw: bool,
    allow_d3d_zero_copy: bool,
    still_refine_enabled: bool,
    consecutive_empty_outputs: u32,
    last_capture_ts_us: u64,
    last_was_still_refine: bool,
    _timer_guard: HighResTimerGuard,
}

impl Drop for MfVideoEncoder {
    fn drop(&mut self) {
        if let Some(backend) = self.backend.take() {
            unsafe {
                let _ = backend.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = backend.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
            drop(backend);
        }
        drop(self.hlsl_converter.take());
        drop(self.gpu_converter.take());
        drop(self.cpu_bgra_upload.take());
        drop(self.cpu_staging.take());
        if self.mf_started {
            unsafe { let _ = MFShutdown(); }
        }
        if self.com_initialized {
            unsafe { CoUninitialize(); }
        }
    }
}

fn free_activate_list(activates_ptr: *mut Option<IMFActivate>, count: u32) {
    if !activates_ptr.is_null() {
        unsafe {
            for i in 0..count as usize {
                drop(ptr::read(activates_ptr.add(i)));
            }
            CoTaskMemFree(Some(activates_ptr as _));
        }
    }
}

fn probe_hw_codec_activatable(codec: VideoCodec) -> bool {
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype_for_codec(codec),
    };
    let mut ptr: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    let ok = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out_info),
            &mut ptr,
            &mut count,
        )
    };
    if ok.is_err() || ptr.is_null() || count == 0 {
        return false;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, count as usize) };
    let mut usable = false;
    let subtype = subtype_for_codec(codec);
    for act in slice.iter().flatten() {
        if let Ok(mft) = unsafe { act.ActivateObject::<IMFTransform>() } {
            let configured = (|| -> anyhow::Result<()> {
                if let Ok(attrs) = unsafe { mft.GetAttributes() } {
                    if unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) } != 0 {
                        unsafe {
                            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                        }
                    }
                }
                let out_type: IMFMediaType = unsafe { MFCreateMediaType()? };
                unsafe {
                    out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    out_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                    out_type.SetUINT32(&MF_MT_AVG_BITRATE, 6_000_000)?;
                    out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(1920, 1080))?;
                    out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(60, 1))?;
                    out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
                    out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                    mft.SetOutputType(0, &out_type, 0)?;
                }
                let in_type: IMFMediaType = unsafe { MFCreateMediaType()? };
                unsafe {
                    in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                    in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(1920, 1080))?;
                    in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(60, 1))?;
                    in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
                    in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                    mft.SetInputType(0, &in_type, 0)?;
                }
                Ok(())
            })()
            .is_ok();
            let _ = unsafe { act.ShutdownObject() };
            if configured {
                usable = true;
                break;
            }
        }
    }
    free_activate_list(ptr, count);
    usable
}

/// Probes actual host encode capability combinations per spec section 6.4.
pub fn probe_encode_capabilities() -> Vec<CodecProfile> {
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let mf_ok = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.is_ok();

    let mut profiles = Vec::new();
    if mf_ok {
        if probe_hw_codec_activatable(VideoCodec::H264) {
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
                    hardware: true,
                });
            }
        }
        if probe_hw_codec_activatable(VideoCodec::Hevc) {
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
                    hardware: true,
                });
            }
        }
        if probe_hw_codec_activatable(VideoCodec::Av1) {
            for (w, h, fps) in [(1920, 1080, 60), (3840, 2160, 60)] {
                profiles.push(CodecProfile {
                    codec: VideoCodec::Av1,
                    profile: "main".into(),
                    width: w,
                    height: h,
                    fps,
                    surface: SurfaceFormat::Nv12,
                    hardware: true,
                });
            }
        }
        unsafe { let _ = MFShutdown(); }
    }
    if com_ok {
        unsafe { CoUninitialize(); }
    }

    // Software fallback baseline always available on Windows via CLSID_MSH264EncoderMFT
    profiles.push(CodecProfile {
        codec: VideoCodec::H264,
        profile: "main".into(),
        width: 1920,
        height: 1080,
        fps: 30,
        surface: SurfaceFormat::Nv12,
        hardware: false,
    });
    profiles.push(CodecProfile {
        codec: VideoCodec::H264,
        profile: "main".into(),
        width: 1280,
        height: 720,
        fps: 30,
        surface: SurfaceFormat::Nv12,
        hardware: false,
    });
    profiles
}

fn read_friendly_name(activate: &IMFActivate) -> String {
    unsafe {
        let mut pwstr = PWSTR::null();
        let mut len = 0u32;
        if activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pwstr, &mut len)
            .is_ok()
            && !pwstr.is_null()
        {
            let slice = std::slice::from_raw_parts(pwstr.0, len as usize);
            let s = String::from_utf16_lossy(slice);
            CoTaskMemFree(Some(pwstr.0 as _));
            return s;
        }
    }
    "MediaFoundation Video MFT".to_string()
}

const MIN_VFR_FRAME_DURATION_US: u64 = 10_000;
const MAX_VFR_FRAME_DURATION_US: u64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MftRateControlParams {
    bitrate_kbps: u32,
    bitrate_bps: u32,
    max_bps: u32,
    vbv_buf_bytes: u32,
    quality: u32,
    use_strict_cbr: bool,
}

fn compute_encoder_quality(bitrate_bps: u32) -> u32 {
    let kbps = bitrate_bps / 1000;
    if kbps >= 22_000 {
        96
    } else if kbps >= 12_000 {
        93
    } else if kbps >= 6_000 {
        90
    } else if kbps >= 3_000 {
        85
    } else if kbps >= LOW_BITRATE_CBR_THRESHOLD_KBPS {
        78
    } else if kbps >= 800 {
        68
    } else if kbps >= 400 {
        58
    } else if kbps >= 200 {
        48
    } else {
        42
    }
}

fn compute_rate_control_params(bitrate_kbps: u32, is_hw: bool) -> MftRateControlParams {
    let clamped_kbps = bitrate_kbps.clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS);
    let bitrate_bps = clamped_kbps.saturating_mul(1000);
    let use_strict_cbr = !is_hw || clamped_kbps < LOW_BITRATE_CBR_THRESHOLD_KBPS;
    let max_bps = if use_strict_cbr {
        ((bitrate_bps as u64 * 11) / 10).min(120_000_000) as u32
    } else {
        ((bitrate_bps as u64 * 5) / 4).min(120_000_000) as u32
    };
    let vbv_buf_bytes = (bitrate_bps / 16).clamp(16_000, 512_000);
    let quality = compute_encoder_quality(bitrate_bps);
    MftRateControlParams {
        bitrate_kbps: clamped_kbps,
        bitrate_bps,
        max_bps,
        vbv_buf_bytes,
        quality,
        use_strict_cbr,
    }
}

fn compute_still_refine_params(
    bitrate_kbps: u32,
    is_hw: bool,
    still_refine_enabled: bool,
) -> Option<MftRateControlParams> {
    if !still_refine_enabled || bitrate_kbps < STILL_REFINE_MIN_BITRATE_KBPS {
        return None;
    }
    let base = compute_rate_control_params(bitrate_kbps, is_hw);
    let refine_mean = ((base.bitrate_bps as u64 * 115) / 100).min(80_000_000) as u32;
    let refine_max = ((base.bitrate_bps as u64 * 125) / 100).min(120_000_000) as u32;
    let refine_vbv = (refine_mean / 16).clamp(16_000, 512_000);
    let refine_quality = (base.quality + 4).min(95);
    Some(MftRateControlParams {
        bitrate_kbps: refine_mean / 1000,
        bitrate_bps: refine_mean,
        max_bps: refine_max,
        vbv_buf_bytes: refine_vbv,
        quality: refine_quality,
        use_strict_cbr: base.use_strict_cbr,
    })
}

fn compute_vfr_sample_timing(
    prev_capture_ts_us: Option<u64>,
    capture_ts_us: u64,
    target_fps: u32,
    current_pts_100ns: i64,
) -> (i64, i64, i64) {
    let fallback_us = (1_000_000u64 / target_fps.clamp(1, 240) as u64)
        .clamp(MIN_VFR_FRAME_DURATION_US, MAX_VFR_FRAME_DURATION_US);
    let dur_us = match prev_capture_ts_us {
        Some(prev) if capture_ts_us > prev => {
            (capture_ts_us - prev).clamp(MIN_VFR_FRAME_DURATION_US, MAX_VFR_FRAME_DURATION_US)
        }
        _ => fallback_us,
    };
    let dur_100ns = (dur_us as i64).saturating_mul(10);
    let ts_100ns = current_pts_100ns;
    let next_pts_100ns = current_pts_100ns.saturating_add(dur_100ns);
    (ts_100ns, dur_100ns, next_pts_100ns)
}

fn apply_rate_control_to_api(api: &ICodecAPI, rc: MftRateControlParams) {
    unsafe {
        let rc_ok = if !rc.use_strict_cbr {
            api.SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &variant_u32(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32),
            )
            .is_ok()
        } else {
            false
        };
        if !rc_ok {
            let _ = api.SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32),
            );
        }
        let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &variant_u32(rc.bitrate_bps));
        let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &variant_u32(rc.max_bps));
        let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &variant_u32(rc.vbv_buf_bytes));
        let _ = api.SetValue(&CODECAPI_AVEncCommonQuality, &variant_u32(rc.quality));
    }
}

fn apply_codec_api_settings(
    api: &ICodecAPI,
    fps: u32,
    bitrate_bps: u32,
    gop_seconds: u32,
    low_latency: bool,
    is_hw: bool,
) {
    let rc = compute_rate_control_params(bitrate_bps / 1000, is_hw);
    let quality_vs_speed = if is_hw { 78 } else { 35 };
    let gop_frames = fps.saturating_mul(gop_seconds.clamp(1, 120)).max(30);
    unsafe {
        let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &variant_bool(low_latency));
        let _ = api.SetValue(&CODECAPI_AVEncCommonQualityVsSpeed, &variant_u32(quality_vs_speed));
    }
    apply_rate_control_to_api(api, rc);
    unsafe {
        // B frames = 0 per spec section 6.5
        let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &variant_u32(0));
        let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &variant_u32(gop_frames));
    }
}

fn configure_bt709_color_attrs(mt: &IMFMediaType, full_range: bool) {
    let range = if full_range {
        MFNominalRange_0_255.0 as u32
    } else {
        MFNominalRange_16_235.0 as u32
    };
    unsafe {
        let _ = mt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
        let _ = mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, range);
    }
}

fn poll_event_no_wait(ev_gen: &IMFMediaEventGenerator) -> anyhow::Result<Option<(u32, IMFMediaEvent)>> {
    match unsafe { ev_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
        Ok(ev) => {
            let ev_type = unsafe { ev.GetType()? };
            if ev_type == MEError.0 as u32 {
                let status = unsafe { ev.GetStatus() };
                return Err(anyhow!("MFT MEError: {status:?}"));
            }
            Ok(Some((ev_type, ev)))
        }
        Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn configure_mft_instance(
    transform: &IMFTransform,
    name: String,
    codec: VideoCodec,
    config: EncoderConfig,
    d3d_device: Option<&ID3D11Device>,
) -> anyhow::Result<MftBackend> {
    let w = config.width & !1;
    let h = config.height & !1;
    let req_fps = config.target_fps.max(1);
    let req_bitrate_bps =
        config.bitrate_kbps.clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS) * 1000;

    let attrs = unsafe { transform.GetAttributes()? };
    let is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) } != 0;
    let mut event_gen = None;
    if is_async {
        unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?; }
        event_gen = Some(transform.cast::<IMFMediaEventGenerator>()?);
    }

    let mut d3d_manager = None;
    if let Some(dev) = d3d_device {
        let mut reset_token = 0u32;
        let mut mgr = None;
        if unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr) }.is_ok() {
            if let Some(mgr) = mgr {
                if unsafe { mgr.ResetDevice(dev, reset_token) }.is_ok() {
                    let raw = mgr.as_raw() as usize;
                    if unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw) }.is_ok() {
                        d3d_manager = Some(mgr);
                    }
                }
            }
        }
    }

    let codec_api = transform.cast::<ICodecAPI>().ok();
    if let Some(api) = &codec_api {
        apply_codec_api_settings(api, req_fps, req_bitrate_bps, config.gop_seconds, config.low_latency, is_async);
    }

    let subtype = subtype_for_codec(codec);
    let output_tiers: [(u32, u32, Option<u32>); 4] = if codec == VideoCodec::H264 {
        [
            (req_fps, req_bitrate_bps, Some(eAVEncH264VProfile_High.0 as u32)),
            (req_fps, req_bitrate_bps, Some(eAVEncH264VProfile_Main.0 as u32)),
            (req_fps.min(60), req_bitrate_bps.min(25_000_000), Some(eAVEncH264VProfile_Main.0 as u32)),
            (req_fps.min(60), req_bitrate_bps.min(16_000_000), None),
        ]
    } else {
        [
            (req_fps, req_bitrate_bps, None),
            (req_fps.min(60), req_bitrate_bps, None),
            (req_fps.min(60), req_bitrate_bps.min(25_000_000), None),
            (req_fps.min(60), req_bitrate_bps.min(16_000_000), None),
        ]
    };

    let mut chosen_fps = req_fps;
    let mut chosen_bitrate_bps = req_bitrate_bps;
    let mut last_out_err = None;
    let mut out_configured = false;

    for (fps_try, br_try, profile_opt) in output_tiers {
        let out_type: IMFMediaType = unsafe { MFCreateMediaType()? };
        let res: anyhow::Result<()> = unsafe {
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, br_try)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(w, h))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps_try, 1))?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            configure_bt709_color_attrs(&out_type, config.full_range);
            if let Some(profile) = profile_opt {
                out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
            }
            transform.SetOutputType(0, &out_type, 0)?;
            Ok(())
        };
        if res.is_ok() {
            chosen_fps = fps_try;
            chosen_bitrate_bps = br_try;
            out_configured = true;
            break;
        }
        last_out_err = res.err();
    }

    if !out_configured {
        return Err(last_out_err.unwrap_or_else(|| anyhow!("SetOutputType({codec:?}) failed")));
    }

    let in_type: IMFMediaType = unsafe { MFCreateMediaType()? };
    unsafe {
        in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(w, h))?;
        in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(chosen_fps, 1))?;
        in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
        in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        configure_bt709_color_attrs(&in_type, config.full_range);
        transform.SetInputType(0, &in_type, 0)?;
    }

    if let Some(api) = &codec_api {
        apply_codec_api_settings(api, chosen_fps, chosen_bitrate_bps, config.gop_seconds, config.low_latency, is_async);
    }

    let out_info = unsafe { transform.GetOutputStreamInfo(0)? };
    let mft_provides_samples = (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
    let output_buf_size = out_info.cbSize.max((w * h).max(2 * 1024 * 1024));

    unsafe {
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
    }

    let mut need_input_count = 0usize;
    if let Some(ev_gen) = &event_gen {
        let wait_start = Instant::now();
        let deadline = wait_start + Duration::from_millis(1000);
        loop {
            match poll_event_no_wait(ev_gen)? {
                Some((ev_type, _)) if ev_type == METransformNeedInput.0 as u32 => {
                    need_input_count += 1;
                    break;
                }
                Some(_) => {}
                None => {
                    if Instant::now() >= deadline {
                        return Err(anyhow!("Async MFT '{name}' timed out waiting for NeedInput"));
                    }
                    smart_mft_poll_wait(wait_start);
                }
            }
        }
    }

    info!(
        encoder = %name,
        ?codec,
        async_mft = is_async,
        d3d_zero_copy = d3d_manager.is_some(),
        width = w,
        height = h,
        fps = chosen_fps,
        bitrate_kbps = chosen_bitrate_bps / 1000,
        "MediaFoundation video encoder initialized"
    );

    Ok(MftBackend {
        name,
        codec,
        transform: transform.clone(),
        event_gen,
        need_input_count,
        codec_api,
        d3d_manager,
        d3d_device_ptr: d3d_device.map(|d| d.as_raw() as usize).unwrap_or(0),
        mft_provides_samples,
        output_buf_size,
        sample_index: 0,
        last_input_ts_us: None,
        current_pts_100ns: 0,
        in_flight_meta: VecDeque::with_capacity(8),
        pending_outputs: VecDeque::new(),
    })
}

fn try_create_software_backend(config: EncoderConfig) -> anyhow::Result<MftBackend> {
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut sw_ptr: *mut Option<IMFActivate> = ptr::null_mut();
    let mut sw_count = 0u32;
    if unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out_info),
            &mut sw_ptr,
            &mut sw_count,
        )
    }
    .is_ok()
        && !sw_ptr.is_null()
        && sw_count > 0
    {
        let acts = unsafe { std::slice::from_raw_parts(sw_ptr, sw_count as usize) };
        for act in acts.iter().flatten() {
            let name = read_friendly_name(act);
            if let Ok(mft) = unsafe { act.ActivateObject::<IMFTransform>() } {
                if let Ok(b) = configure_mft_instance(&mft, name, VideoCodec::H264, config, None) {
                    free_activate_list(sw_ptr, sw_count);
                    return Ok(b);
                }
            }
        }
        free_activate_list(sw_ptr, sw_count);
    }

    let sw_mft: IMFTransform = unsafe {
        CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)?
    };
    configure_mft_instance(
        &sw_mft,
        "Microsoft H.264 Software MFT".to_string(),
        VideoCodec::H264,
        config,
        None,
    )
}

fn try_create_hw_codec(
    codec: VideoCodec,
    config: EncoderConfig,
    d3d_device: Option<&ID3D11Device>,
) -> Option<MftBackend> {
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype_for_codec(codec),
    };
    let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    if unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out_info),
            &mut activates_ptr,
            &mut count,
        )
    }
    .is_err()
        || activates_ptr.is_null()
        || count == 0
    {
        return None;
    }

    let activates = unsafe { std::slice::from_raw_parts(activates_ptr, count as usize) };
    let mut found = None;
    for act in activates.iter().flatten() {
        let name = read_friendly_name(act);
        if let Ok(mft) = unsafe { act.ActivateObject::<IMFTransform>() } {
            match configure_mft_instance(&mft, name.clone(), codec, config, d3d_device) {
                Ok(b) => {
                    found = Some(b);
                    break;
                }
                Err(err) => {
                    warn!(encoder = %name, ?codec, error = %err, "HW MFT init failed; trying CPU feed or next");
                    if d3d_device.is_some() {
                        if let Ok(mft_cpu) = unsafe { act.ActivateObject::<IMFTransform>() } {
                            if let Ok(b) = configure_mft_instance(
                                &mft_cpu,
                                format!("{name} (CPU Feed)"),
                                codec,
                                config,
                                None,
                            ) {
                                found = Some(b);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    free_activate_list(activates_ptr, count);
    found
}

fn try_create_backend(
    config: EncoderConfig,
    d3d_device: Option<&ID3D11Device>,
    allow_hw: bool,
) -> anyhow::Result<MftBackend> {
    if allow_hw {
        let order: &[VideoCodec] = match config.codec {
            VideoCodec::Av1 => &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
            VideoCodec::Hevc => &[VideoCodec::Hevc, VideoCodec::H264],
            VideoCodec::H264 => &[VideoCodec::H264],
        };
        for &c in order {
            if let Some(b) = try_create_hw_codec(c, config, d3d_device) {
                return Ok(b);
            }
        }
    }
    try_create_software_backend(config)
}

impl MfVideoEncoder {
    pub fn new(config: EncoderConfig) -> Result<Self> {
        let com_res = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_initialized = com_res.is_ok();
        if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
            if com_initialized {
                unsafe { CoUninitialize() };
            }
            return Err(RdError::Codec(format!("MFStartup 失败: {err}")));
        }

        let backend = match try_create_backend(config, None, config.allow_hardware) {
            Ok(b) => b,
            Err(err) => {
                unsafe {
                    let _ = MFShutdown();
                    if com_initialized {
                        CoUninitialize();
                    }
                }
                return Err(RdError::Codec(format!("创建视频编码器失败: {err}")));
            }
        };

        let mut effective = config;
        effective.codec = backend.codec;
        effective.bitrate_kbps = effective
            .bitrate_kbps
            .clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS);
        Ok(Self {
            config: effective,
            backend: Some(backend),
            hlsl_converter: None,
            gpu_converter: None,
            cpu_bgra_upload: None,
            cpu_staging: None,
            h264_cache: H264ParamSetCache::default(),
            hevc_cache: HevcParamSetCache::default(),
            com_initialized,
            mf_started: true,
            allow_hw: config.allow_hardware,
            allow_d3d_zero_copy: true,
            still_refine_enabled: true,
            consecutive_empty_outputs: 0,
            last_capture_ts_us: 0,
            last_was_still_refine: false,
            _timer_guard: HighResTimerGuard::acquire_1ms(),
        })
    }

    fn backend(&self) -> &MftBackend {
        self.backend.as_ref().expect("MFT backend active")
    }

    fn backend_mut(&mut self) -> &mut MftBackend {
        self.backend.as_mut().expect("MFT backend active")
    }

    fn reset_param_caches(&mut self) {
        self.h264_cache = H264ParamSetCache::default();
        self.hevc_cache = HevcParamSetCache::default();
    }

    fn replace_backend(&mut self, next: MftBackend) {
        if let Some(prev) = self.backend.take() {
            unsafe {
                let _ = prev.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = prev.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
            drop(prev);
        }
        self.config.codec = next.codec;
        self.backend = Some(next);
    }

    fn downgrade_backend(&mut self, reason: &str) -> Result<bool> {
        if self.backend().d3d_manager.is_some() {
            self.allow_d3d_zero_copy = false;
            warn!(reason, "downgrading MFT from D3D11 zero-copy to CPU feed");
            let next = try_create_backend(self.config, None, self.allow_hw)
                .map_err(|e| RdError::Codec(e.to_string()))?;
            self.replace_backend(next);
            self.reset_param_caches();
            self.consecutive_empty_outputs = 0;
            return Ok(true);
        }
        if self.allow_hw {
            self.allow_hw = false;
            self.allow_d3d_zero_copy = false;
            warn!(reason, "downgrading MFT to H.264 software MFT");
            let next = try_create_software_backend(self.config)
                .map_err(|e| RdError::Codec(e.to_string()))?;
            self.replace_backend(next);
            self.reset_param_caches();
            self.consecutive_empty_outputs = 0;
            return Ok(true);
        }
        Ok(false)
    }

    fn ensure_gpu_or_d3d_setup(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_w: u32,
        src_h: u32,
    ) -> anyhow::Result<()> {
        let dst_w = (self.config.width & !1).max(2);
        let dst_h = (self.config.height & !1).max(2);

        let need_hlsl = match &self.hlsl_converter {
            Some(c) => {
                c.src_width != src_w
                    || c.src_height != src_h
                    || c.dst_width != dst_w
                    || c.dst_height != dst_h
                    || c.full_range != self.config.full_range
                    || c.device.as_raw() != device.as_raw()
            }
            None => true,
        };

        if need_hlsl {
            match HlslBt709Converter::new(device, src_w, src_h, dst_w, dst_h, self.config.full_range) {
                Ok(hlsl) => {
                    let dev_ptr = device.as_raw() as usize;
                    let need_rebind = self.backend().d3d_manager.is_none()
                        || self.backend().d3d_device_ptr != dev_ptr;
                    if self.allow_d3d_zero_copy && self.allow_hw && need_rebind {
                        if let Ok(d3d_backend) = try_create_backend(self.config, Some(device), true) {
                            self.replace_backend(d3d_backend);
                            self.reset_param_caches();
                        }
                    }
                    self.hlsl_converter = Some(hlsl);
                    self.gpu_converter = None;
                    self.cpu_bgra_upload = None;
                    self.cpu_staging = None;
                    return Ok(());
                }
                Err(err) => {
                    debug!(error = %err, "HLSL CSC init failed; trying D3D11 VideoProcessor");
                    self.hlsl_converter = None;
                }
            }
        } else {
            return Ok(());
        }

        let need_vp = match &self.gpu_converter {
            Some(c) => {
                c.src_width != src_w
                    || c.src_height != src_h
                    || c.dst_width != dst_w
                    || c.dst_height != dst_h
                    || c.device.as_raw() != device.as_raw()
            }
            None => true,
        };
        if need_vp {
            if let Ok(conv) = GpuColorConverter::new(device, context, src_w, src_h, dst_w, dst_h) {
                let dev_ptr = device.as_raw() as usize;
                let need_rebind = self.backend().d3d_manager.is_none()
                    || self.backend().d3d_device_ptr != dev_ptr;
                if self.allow_d3d_zero_copy && self.allow_hw && need_rebind {
                    if let Ok(d3d_backend) = try_create_backend(self.config, Some(device), true) {
                        self.replace_backend(d3d_backend);
                        self.reset_param_caches();
                    }
                }
                self.gpu_converter = Some(conv);
                self.cpu_bgra_upload = None;
                self.cpu_staging = None;
            }
        }
        Ok(())
    }

    fn make_gpu_sample(nv12_tex: &ID3D11Texture2D, ts_100ns: i64, dur_100ns: i64) -> anyhow::Result<IMFSample> {
        let buffer = unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false)? };
        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
            if let Ok(contig_len) = unsafe { buf2d.GetContiguousLength() } {
                unsafe { let _ = buffer.SetCurrentLength(contig_len); }
            }
        }
        let sample = unsafe { MFCreateSample()? };
        unsafe {
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(ts_100ns)?;
            sample.SetSampleDuration(dur_100ns)?;
        }
        Ok(sample)
    }

    fn make_cpu_sample(nv12_bytes: &[u8], ts_100ns: i64, dur_100ns: i64) -> anyhow::Result<IMFSample> {
        let buffer = unsafe { MFCreateMemoryBuffer(nv12_bytes.len() as u32)? };
        let mut ptr_buf = ptr::null_mut();
        unsafe {
            buffer.Lock(&mut ptr_buf, None, None)?;
            ptr::copy_nonoverlapping(nv12_bytes.as_ptr(), ptr_buf, nv12_bytes.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(nv12_bytes.len() as u32)?;
        }
        let sample = unsafe { MFCreateSample()? };
        unsafe {
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(ts_100ns)?;
            sample.SetSampleDuration(dur_100ns)?;
        }
        Ok(sample)
    }

    fn read_output_sample(&mut self) -> anyhow::Result<Option<(Vec<u8>, bool)>> {
        let w = self.config.width & !1;
        let h = self.config.height & !1;
        let backend = self.backend_mut();
        for attempt in 0..2 {
            let allocated = if backend.mft_provides_samples {
                None
            } else {
                let s = unsafe { MFCreateSample()? };
                let b = unsafe { MFCreateMemoryBuffer(backend.output_buf_size)? };
                unsafe { s.AddBuffer(&b)? };
                Some(s)
            };
            let mut out_buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(allocated),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = unsafe { backend.transform.ProcessOutput(0, &mut out_buffers, &mut status) };
            let out_sample = unsafe { ManuallyDrop::take(&mut out_buffers[0].pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut out_buffers[0].pEvents) };

            match res {
                Ok(()) => {
                    let Some(sample) = out_sample else { return Ok(None); };
                    let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }
                        .unwrap_or(0)
                        != 0;
                    let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
                    let mut data_ptr = ptr::null_mut();
                    let mut len = 0u32;
                    unsafe { buffer.Lock(&mut data_ptr, None, Some(&mut len))? };
                    let bytes = if len > 0 && !data_ptr.is_null() {
                        Some((
                            unsafe { std::slice::from_raw_parts(data_ptr, len as usize).to_vec() },
                            clean_point,
                        ))
                    } else {
                        None
                    };
                    unsafe { buffer.Unlock()? };
                    return Ok(bytes);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE && attempt == 0 => {
                    let new_type = unsafe { backend.transform.GetOutputAvailableType(0, 0)? };
                    unsafe { backend.transform.SetOutputType(0, &new_type, 0)? };
                    let out_info = unsafe { backend.transform.GetOutputStreamInfo(0)? };
                    backend.mft_provides_samples =
                        (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                    backend.output_buf_size = out_info.cbSize.max((w * h).max(2 * 1024 * 1024));
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(None)
    }

    fn enqueue_decoded_output(&mut self, chunk: Vec<u8>, clean_point: bool) {
        let fallback_ts = self.last_capture_ts_us;
        let (capture_ts_us, still_refine) = self
            .backend_mut()
            .in_flight_meta
            .pop_front()
            .unwrap_or((fallback_ts, false));
        self.backend_mut().pending_outputs.push_back(PendingMftOutput {
            data: chunk,
            clean_point,
            capture_ts_us,
            still_refine,
        });
    }

    fn poll_pending_nonblocking(&mut self) -> anyhow::Result<()> {
        if let Some(ev_gen) = self.backend().event_gen.clone() {
            for _ in 0..8 {
                match poll_event_no_wait(&ev_gen)? {
                    Some((ev_type, _)) if ev_type == METransformNeedInput.0 as u32 => {
                        self.backend_mut().need_input_count += 1;
                    }
                    Some((ev_type, _)) if ev_type == METransformHaveOutput.0 as u32 => {
                        if let Some((chunk, cp)) = self.read_output_sample()? {
                            if !chunk.is_empty() {
                                self.enqueue_decoded_output(chunk, cp);
                            }
                        }
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        } else {
            while let Some((chunk, cp)) = self.read_output_sample()? {
                if !chunk.is_empty() {
                    self.enqueue_decoded_output(chunk, cp);
                }
            }
        }
        Ok(())
    }

    fn process_sample(
        &mut self,
        sample: &IMFSample,
        capture_ts_us: u64,
        still_refine: bool,
    ) -> anyhow::Result<Option<PendingMftOutput>> {
        if let Some(ev_gen) = self.backend().event_gen.clone() {
            if self.backend().need_input_count == 0 {
                let wait_start = Instant::now();
                let deadline = wait_start + Duration::from_millis(300);
                while self.backend().need_input_count == 0 {
                    match poll_event_no_wait(&ev_gen)? {
                        Some((ev_type, _)) if ev_type == METransformNeedInput.0 as u32 => {
                            self.backend_mut().need_input_count += 1;
                        }
                        Some((ev_type, _)) if ev_type == METransformHaveOutput.0 as u32 => {
                            if let Some((chunk, cp)) = self.read_output_sample()? {
                                if !chunk.is_empty() {
                                    self.enqueue_decoded_output(chunk, cp);
                                }
                            }
                        }
                        Some(_) => {}
                        None => {
                            if Instant::now() >= deadline {
                                return Err(anyhow!("Async MFT timed out waiting for NeedInput"));
                            }
                            smart_mft_poll_wait(wait_start);
                        }
                    }
                }
            }
            self.backend_mut().need_input_count -= 1;
            unsafe { self.backend().transform.ProcessInput(0, sample, 0)?; }
            self.backend_mut()
                .in_flight_meta
                .push_back((capture_ts_us, still_refine));

            let output_wait_start = Instant::now();
            let overall_deadline = output_wait_start + Duration::from_millis(150);
            let mut post_need_input_deadline: Option<Instant> = None;

            loop {
                match poll_event_no_wait(&ev_gen)? {
                    Some((ev_type, _)) if ev_type == METransformHaveOutput.0 as u32 => {
                        if let Some((chunk, cp)) = self.read_output_sample()? {
                            if !chunk.is_empty() {
                                self.enqueue_decoded_output(chunk, cp);
                                return Ok(self.backend_mut().pending_outputs.pop_front());
                            }
                        }
                    }
                    Some((ev_type, _)) if ev_type == METransformNeedInput.0 as u32 => {
                        self.backend_mut().need_input_count += 1;
                        if !self.backend().pending_outputs.is_empty() {
                            return Ok(self.backend_mut().pending_outputs.pop_front());
                        }
                        if post_need_input_deadline.is_none() {
                            post_need_input_deadline = Some(Instant::now() + Duration::from_millis(6));
                        }
                    }
                    Some(_) => {}
                    None => {
                        let now = Instant::now();
                        if !self.backend().pending_outputs.is_empty() {
                            return Ok(self.backend_mut().pending_outputs.pop_front());
                        }
                        if let Some(short_dl) = post_need_input_deadline {
                            if now >= short_dl {
                                return Ok(None);
                            }
                        } else if now >= overall_deadline {
                            return Err(anyhow!("Async MFT stalled"));
                        }
                        smart_mft_poll_wait(output_wait_start);
                    }
                }
            }
        } else {
            unsafe { self.backend().transform.ProcessInput(0, sample, 0)?; }
            self.backend_mut()
                .in_flight_meta
                .push_back((capture_ts_us, still_refine));
            while let Some((chunk, cp)) = self.read_output_sample()? {
                if !chunk.is_empty() {
                    self.enqueue_decoded_output(chunk, cp);
                }
            }
            Ok(self.backend_mut().pending_outputs.pop_front())
        }
    }

    fn wrap_encoded(
        &mut self,
        raw_bytes: &[u8],
        clean_point: bool,
        capture_ts_us: u64,
        encode_us: u32,
        still_refine: bool,
    ) -> EncodedFrame {
        let dst_w = (self.config.width & !1).max(2);
        let dst_h = (self.config.height & !1).max(2);
        let codec = self.backend().codec;
        let (mut normalized, is_keyframe, profile_level, param_sets) = match codec {
            VideoCodec::Hevc => {
                let (data, is_key) = self.hevc_cache.normalize_annexb_frame(raw_bytes);
                let ps = self.hevc_cache.parameter_sets_annexb();
                (data, is_key, [0x01, 0x06, 0x96], ps)
            }
            VideoCodec::H264 => {
                let (data, is_key, pl) = self.h264_cache.normalize_annexb_frame(raw_bytes);
                let ps = self.h264_cache.parameter_sets_annexb();
                (data, is_key, pl, ps)
            }
            VideoCodec::Av1 => (raw_bytes.to_vec(), clean_point, [0, 0, 0], Vec::new()),
        };

        // Ensure every IDR keyframe is 100% self-contained with cached SPS/PPS(/VPS) even on
        // hardware MFT drivers that omit repeated parameter sets on mid-stream ForceKeyFrame IDRs.
        if is_keyframe && !param_sets.is_empty() && !normalized.starts_with(&param_sets) {
            let mut full = Vec::with_capacity(param_sets.len() + normalized.len());
            full.extend_from_slice(&param_sets);
            full.extend_from_slice(&normalized);
            normalized = full;
        }

        let mut flags = 0u16;
        if is_keyframe {
            flags |= VIDEO_FLAG_KEYFRAME;
        }
        if still_refine {
            flags |= VIDEO_FLAG_STILL_REFINE;
        }
        if self.config.full_range {
            flags |= VIDEO_FLAG_FULL_RANGE;
        }

        EncodedFrame {
            codec,
            data: Bytes::from(normalized),
            parameter_sets: Bytes::from(param_sets),
            width: dst_w,
            height: dst_h,
            is_keyframe,
            flags,
            profile_level,
            capture_ts_us,
            encode_us,
        }
    }

    fn encode_once(
        &mut self,
        frame: &CapturedFrame,
        req: EncodeRequest,
    ) -> anyhow::Result<Option<EncodedFrame>> {
        let start = Instant::now();
        let src_w = (frame.width & !1).max(2);
        let src_h = (frame.height & !1).max(2);
        let dst_w = (self.config.width & !1).max(2);
        let dst_h = (self.config.height & !1).max(2);
        self.last_capture_ts_us = frame.timestamp_us;

        let is_hw = self.is_hardware();
        let refine_params = if req.still_refine {
            compute_still_refine_params(self.config.bitrate_kbps, is_hw, self.still_refine_enabled)
        } else {
            None
        };
        let effective_still_refine = refine_params.is_some();

        if let Some(api) = self.backend().codec_api.clone() {
            if let Some(refine_rc) = refine_params {
                // Bounded proportional boost (<=1.25x within VBV) on static-screen refinement
                // strictly gated above STILL_REFINE_MIN_BITRATE_KBPS so narrow links never spike.
                apply_rate_control_to_api(&api, refine_rc);
                self.last_was_still_refine = true;
            } else if self.last_was_still_refine {
                let normal_rc = compute_rate_control_params(self.config.bitrate_kbps, is_hw);
                apply_rate_control_to_api(&api, normal_rc);
                self.last_was_still_refine = false;
            }
            // Always honor force_keyframe even when still_refine is set, so static-screen IDR requests never get dropped.
            if req.force_keyframe {
                unsafe {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1));
                }
            }
        }

        let (ts_100ns, dur_100ns, next_pts_100ns) = compute_vfr_sample_timing(
            self.backend().last_input_ts_us,
            frame.timestamp_us,
            self.config.target_fps,
            self.backend().current_pts_100ns,
        );
        {
            let backend = self.backend_mut();
            backend.last_input_ts_us = Some(frame.timestamp_us);
            backend.current_pts_100ns = next_pts_100ns;
            backend.sample_index += 1;
        }

        let sample = match &frame.surface {
            FrameSurface::GpuD3D11 { texture, device, context } => {
                self.ensure_gpu_or_d3d_setup(device, context, src_w, src_h)?;
                let has_d3d_mgr = self.backend().d3d_manager.is_some();
                let converted_nv12 = if let Some(hlsl) = self.hlsl_converter.as_mut() {
                    Some(hlsl.convert_bgra_to_nv12(context, texture)?)
                } else if let Some(conv) = self.gpu_converter.as_mut() {
                    Some(conv.convert_bgra_to_nv12(context, texture)?)
                } else {
                    None
                };

                if let Some(nv12_tex) = converted_nv12 {
                    if has_d3d_mgr {
                        Self::make_gpu_sample(&nv12_tex, ts_100ns, dur_100ns)?
                    } else {
                        let need_staging = match &self.cpu_staging {
                            Some(s) => {
                                !s.is_nv12
                                    || s.width != dst_w
                                    || s.height != dst_h
                                    || s.device.as_raw() != device.as_raw()
                            }
                            None => true,
                        };
                        if need_staging {
                            self.cpu_staging = Some(CpuStagingFallback::new(device, dst_w, dst_h, true)?);
                        }
                        let nv12_bytes = self
                            .cpu_staging
                            .as_mut()
                            .unwrap()
                            .read_nv12(context, &nv12_tex, dst_w, dst_h)?;
                        Self::make_cpu_sample(nv12_bytes, ts_100ns, dur_100ns)?
                    }
                } else {
                    let need_staging = match &self.cpu_staging {
                        Some(s) => {
                            s.is_nv12
                                || s.width != src_w
                                || s.height != src_h
                                || s.device.as_raw() != device.as_raw()
                        }
                        None => true,
                    };
                    if need_staging {
                        self.cpu_staging = Some(CpuStagingFallback::new(device, src_w, src_h, false)?);
                    }
                    let nv12_bytes = self
                        .cpu_staging
                        .as_mut()
                        .unwrap()
                        .read_nv12(context, texture, dst_w, dst_h)?;
                    Self::make_cpu_sample(nv12_bytes, ts_100ns, dur_100ns)?
                }
            }
            FrameSurface::CpuBgra { data, stride } => {
                // When the hardware MFT is bound to a D3D11 device manager (e.g. after transitioning
                // from normal desktop DXGI to Lock Screen / SYSTEM helper capture), upload BGRA into
                // a reusable D3D11 texture and run GPU HLSL CSC so NVENC/QSV/AMF stays zero-copy
                // without downgrading or failing on a CPU IMFMediaBuffer.
                let active_d3d_dev = if self.backend().d3d_manager.is_some() {
                    self.hlsl_converter
                        .as_ref()
                        .map(|h| h.device.clone())
                        .or_else(|| self.gpu_converter.as_ref().map(|g| g.device.clone()))
                } else {
                    None
                };

                if let Some(device) = active_d3d_dev {
                    let context = unsafe { device.GetImmediateContext()? };
                    self.ensure_gpu_or_d3d_setup(&device, &context, src_w, src_h)?;
                    let need_upload = match &self.cpu_bgra_upload {
                        Some((d, _, w, h)) => {
                            d.as_raw() != device.as_raw() || *w != src_w || *h != src_h
                        }
                        None => true,
                    };
                    if need_upload {
                        let desc = D3D11_TEXTURE2D_DESC {
                            Width: src_w,
                            Height: src_h,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Usage: D3D11_USAGE_DEFAULT,
                            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                            ..Default::default()
                        };
                        let mut tex = None;
                        unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
                        let tex = tex.ok_or_else(|| anyhow!("CreateTexture2D(cpu_upload) null"))?;
                        self.cpu_bgra_upload = Some((device.clone(), tex, src_w, src_h));
                    }
                    let upload_tex = self.cpu_bgra_upload.as_ref().unwrap().1.clone();
                    let min_bytes = (*stride as usize).saturating_mul(src_h as usize);
                    if data.len() < min_bytes {
                        return Err(anyhow!(
                            "CpuBgra buffer too small: {} < {}",
                            data.len(),
                            min_bytes
                        ));
                    }
                    unsafe {
                        context.UpdateSubresource(
                            &upload_tex,
                            0,
                            None,
                            data.as_ptr() as *const core::ffi::c_void,
                            *stride,
                            0,
                        );
                    }
                    let converted_nv12 = if let Some(hlsl) = self.hlsl_converter.as_mut() {
                        Some(hlsl.convert_bgra_to_nv12(&context, &upload_tex)?)
                    } else if let Some(conv) = self.gpu_converter.as_mut() {
                        Some(conv.convert_bgra_to_nv12(&context, &upload_tex)?)
                    } else {
                        None
                    };
                    if let Some(nv12_tex) = converted_nv12 {
                        Self::make_gpu_sample(&nv12_tex, ts_100ns, dur_100ns)?
                    } else {
                        let mut nv12 = Vec::new();
                        bgra_to_nv12_scaled(
                            data,
                            *stride as usize,
                            src_w as usize,
                            src_h as usize,
                            dst_w as usize,
                            dst_h as usize,
                            &mut nv12,
                        );
                        Self::make_cpu_sample(&nv12, ts_100ns, dur_100ns)?
                    }
                } else {
                    let mut nv12 = Vec::new();
                    bgra_to_nv12_scaled(
                        data,
                        *stride as usize,
                        src_w as usize,
                        src_h as usize,
                        dst_w as usize,
                        dst_h as usize,
                        &mut nv12,
                    );
                    Self::make_cpu_sample(&nv12, ts_100ns, dur_100ns)?
                }
            }
        };

        let Some(out) =
            self.process_sample(&sample, frame.timestamp_us, effective_still_refine)?
        else {
            return Ok(None);
        };
        Ok(Some(self.wrap_encoded(
            &out.data,
            out.clean_point,
            out.capture_ts_us,
            start.elapsed().as_micros() as u32,
            out.still_refine,
        )))
    }
}

impl VideoEncoder for MfVideoEncoder {
    fn encoder_name(&self) -> &str {
        &self.backend().name
    }

    fn config(&self) -> EncoderConfig {
        self.config
    }

    fn is_hardware(&self) -> bool {
        self.allow_hw && self.backend().event_gen.is_some()
    }

    fn current_parameter_sets(&self) -> Bytes {
        match self.backend().codec {
            VideoCodec::Hevc => Bytes::from(self.hevc_cache.parameter_sets_annexb()),
            VideoCodec::H264 => Bytes::from(self.h264_cache.parameter_sets_annexb()),
            VideoCodec::Av1 => Bytes::new(),
        }
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<()> {
        let is_hw = self.is_hardware();
        let rc = compute_rate_control_params(bitrate_kbps, is_hw);
        self.config.bitrate_kbps = rc.bitrate_kbps;
        if let Some(api) = self.backend().codec_api.clone() {
            apply_rate_control_to_api(&api, rc);
        }
        self.last_was_still_refine = false;
        Ok(())
    }

    fn set_still_refine_enabled(&mut self, enabled: bool) {
        self.still_refine_enabled = enabled;
        if !enabled && self.last_was_still_refine {
            let is_hw = self.is_hardware();
            let rc = compute_rate_control_params(self.config.bitrate_kbps, is_hw);
            if let Some(api) = self.backend().codec_api.clone() {
                apply_rate_control_to_api(&api, rc);
            }
            self.last_was_still_refine = false;
        }
    }

    fn still_refine_enabled(&self) -> bool {
        self.still_refine_enabled
    }

    fn reconfigure(&mut self, mut config: EncoderConfig) -> Result<()> {
        config.bitrate_kbps = config
            .bitrate_kbps
            .clamp(MIN_VIDEO_BITRATE_KBPS, MAX_VIDEO_BITRATE_KBPS);
        config.target_fps = config.target_fps.max(1);
        if config == self.config {
            return Ok(());
        }
        let d3d_dev = if self.allow_d3d_zero_copy && self.allow_hw {
            self.hlsl_converter
                .as_ref()
                .map(|h| h.device.clone())
                .or_else(|| self.gpu_converter.as_ref().map(|g| g.device.clone()))
        } else {
            None
        };
        self.config = config;
        self.last_was_still_refine = false;
        self.hlsl_converter = None;
        self.gpu_converter = None;
        self.cpu_bgra_upload = None;
        self.cpu_staging = None;
        self.reset_param_caches();
        self.consecutive_empty_outputs = 0;
        let next = try_create_backend(config, d3d_dev.as_ref(), self.allow_hw)
            .map_err(|e| RdError::Codec(format!("重配编码器失败: {e}")))?;
        self.replace_backend(next);
        Ok(())
    }

    fn encode_ex(
        &mut self,
        frame: &CapturedFrame,
        mut req: EncodeRequest,
    ) -> Result<Option<EncodedFrame>> {
        for _ in 0..3 {
            match self.encode_once(frame, req) {
                Ok(Some(out)) => {
                    self.consecutive_empty_outputs = 0;
                    return Ok(Some(out));
                }
                Ok(None) => {
                    self.consecutive_empty_outputs += 1;
                    if self.consecutive_empty_outputs >= 12
                        && self.downgrade_backend("encoder produced 0 frames after 12 inputs")?
                    {
                        req.force_keyframe = true;
                        continue;
                    }
                    return Ok(None);
                }
                Err(err) => {
                    if self.downgrade_backend(&format!("{err:#}"))? {
                        req.force_keyframe = true;
                        continue;
                    }
                    return Err(RdError::Codec(format!("视频编码失败: {err:#}")));
                }
            }
        }
        Ok(None)
    }

    fn drain_pending(&mut self) -> Result<Option<EncodedFrame>> {
        if self.backend().pending_outputs.is_empty() {
            let _ = self.poll_pending_nonblocking();
        }
        if let Some(out) = self.backend_mut().pending_outputs.pop_front() {
            return Ok(Some(self.wrap_encoded(
                &out.data,
                out.clean_point,
                out.capture_ts_us,
                0,
                out.still_refine,
            )));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rd_capture::create_capture_backend;
    use rd_protocol::nal::{split_annexb_nals, NAL_PPS, NAL_SLICE_IDR, NAL_SPS};

    #[test]
    fn probes_capabilities_and_encodes_synthetic_1080p60_keyframe() {
        let caps = probe_encode_capabilities();
        assert!(!caps.is_empty());

        let mut cap = create_capture_backend("synthetic", None).unwrap();
        cap.initialize().unwrap();
        let cfg = EncoderConfig::new(VideoCodec::H264, 1920, 1080, 60, 8_000);
        let mut enc = MfVideoEncoder::new(cfg).expect("H264 encoder init");

        let mut out = None;
        for i in 0..10 {
            let f = cap.capture_frame().unwrap().unwrap();
            if let Some(pkt) = enc
                .encode_ex(
                    &f,
                    EncodeRequest {
                        force_keyframe: i == 0,
                        still_refine: false,
                    },
                )
                .unwrap()
            {
                out = Some(pkt);
                break;
            }
        }
        let pkt = out.expect("encoded keyframe");
        assert!(pkt.is_keyframe);
        let nals = split_annexb_nals(&pkt.data);
        assert!(nals.iter().any(|n| n.nal_type == NAL_SPS));
        assert!(nals.iter().any(|n| n.nal_type == NAL_PPS));
        assert!(nals.iter().any(|n| n.nal_type == NAL_SLICE_IDR));
    }

    #[test]
    fn hlsl_bicubic_downscale_and_still_refine_encode_succeeds() {
        let mut cap = create_capture_backend("synthetic", None).unwrap();
        cap.initialize().unwrap();
        // Capture is 1920x1080 synthetic, encode at 1280x720 to exercise Catmull-Rom 5-tap GPU downscale
        let cfg = EncoderConfig::new(VideoCodec::H264, 1280, 720, 30, 6_000);
        let mut enc = MfVideoEncoder::new(cfg).expect("H264 downscale encoder init");

        let mut got_refine = false;
        let mut got_post_refine = false;
        for i in 0..16 {
            let f = cap.capture_frame().unwrap().unwrap();
            let req = EncodeRequest {
                force_keyframe: i == 0,
                still_refine: i == 5,
            };
            if let Some(pkt) = enc.encode_ex(&f, req).unwrap() {
                assert_eq!(pkt.width, 1280);
                assert_eq!(pkt.height, 720);
                if (pkt.flags & VIDEO_FLAG_STILL_REFINE) != 0 {
                    got_refine = true;
                } else if got_refine {
                    got_post_refine = true;
                    break;
                }
            }
        }
        assert!(got_refine, "still_refine frame should encode cleanly");
        assert!(got_post_refine, "normal frame after still_refine should restore rate control cleanly");
    }

    #[test]
    fn gpu_dxgi_to_cpu_bgra_secure_desktop_and_back_preserves_encoding() {
        let mut dxgi = create_capture_backend("dxgi", None).expect("dxgi backend");
        let first_gpu = dxgi.capture_forced().expect("capture gpu").expect("first frame");
        let w = (first_gpu.width & !1).min(1920);
        let h = (first_gpu.height & !1).min(1080);

        let cfg = EncoderConfig::new(VideoCodec::H264, w, h, 30, 6_000);
        let mut enc = MfVideoEncoder::new(cfg).expect("H264 encoder init");

        // Phase 1: Normal desktop GPU D3D11 frame
        let mut phase1_ok = false;
        for i in 0..8 {
            if let Some(pkt) = enc
                .encode_ex(
                    &first_gpu,
                    EncodeRequest {
                        force_keyframe: i == 0,
                        still_refine: false,
                    },
                )
                .expect("phase 1 gpu encode")
            {
                assert!(!pkt.data.is_empty());
                phase1_ok = true;
                break;
            }
        }
        assert!(phase1_ok, "Phase 1 GPU frame should encode");

        // Phase 2: Simulate Lock Screen / Winlogon CpuBgra frame from SYSTEM helper
        let stride = first_gpu.width * 4;
        let mut bgra = vec![0u8; (stride * first_gpu.height) as usize];
        for px in bgra.as_chunks_mut::<4>().0 {
            *px = [0xC0, 0x80, 0x30, 0xFF];
        }
        let cpu_frame = CapturedFrame {
            width: first_gpu.width,
            height: first_gpu.height,
            timestamp_us: first_gpu.timestamp_us + 33_000,
            display_numeric_id: first_gpu.display_numeric_id,
            dirty_area_ratio: 1.0,
            surface: FrameSurface::CpuBgra { data: bgra, stride },
        };
        let mut phase2_ok = false;
        for i in 0..8 {
            if let Some(pkt) = enc
                .encode_ex(
                    &cpu_frame,
                    EncodeRequest {
                        force_keyframe: i == 0,
                        still_refine: false,
                    },
                )
                .expect("phase 2 cpu bgra lockscreen encode")
            {
                assert!(!pkt.data.is_empty());
                phase2_ok = true;
                break;
            }
        }
        assert!(phase2_ok, "Phase 2 CpuBgra Lock Screen frame should encode without failing D3D MFT");

        // Phase 3: Simulate unlocking back to normal desktop (new GPU D3D11 device!)
        dxgi.stop();
        let mut dxgi2 = create_capture_backend("dxgi", None).expect("dxgi backend recreated");
        let second_gpu = dxgi2.capture_forced().expect("capture gpu 2").expect("second frame");
        let mut phase3_ok = false;
        for i in 0..8 {
            if let Some(pkt) = enc
                .encode_ex(
                    &second_gpu,
                    EncodeRequest {
                        force_keyframe: i == 0,
                        still_refine: false,
                    },
                )
                .expect("phase 3 recreated gpu device encode")
            {
                assert!(!pkt.data.is_empty());
                phase3_ok = true;
                break;
            }
        }
        assert!(phase3_ok, "Phase 3 recreated GPU D3D11 device after unlock should encode cleanly");
        dxgi2.stop();
    }

    #[test]
    fn low_bitrate_rate_control_enforces_strict_cbr_tight_vbv_and_no_additive_spike() {
        // Below 80 kbps clamps to 80 kbps
        let rc_floor = compute_rate_control_params(50, true);
        assert_eq!(rc_floor.bitrate_kbps, MIN_VIDEO_BITRATE_KBPS);
        assert_eq!(rc_floor.bitrate_bps, 80_000);
        assert!(rc_floor.use_strict_cbr);
        assert_eq!(rc_floor.max_bps, 88_000);
        assert_eq!(rc_floor.vbv_buf_bytes, 16_000);
        assert!((40..=70).contains(&rc_floor.quality));

        // 300 kbps HW & SW must both use strict CBR with 1.1x max and tight VBV (never +3 Mbps / 256 KB)
        for is_hw in [true, false] {
            let rc = compute_rate_control_params(300, is_hw);
            assert!(rc.use_strict_cbr);
            assert_eq!(rc.bitrate_bps, 300_000);
            assert_eq!(rc.max_bps, 330_000);
            assert_eq!(rc.vbv_buf_bytes, 18_750);
            assert!((40..=70).contains(&rc.quality));
        }

        // 1499 kbps still strict CBR; 1500 kbps HW switches to PeakConstrainedVBR with <=1.25x cap
        let rc_1499 = compute_rate_control_params(1_499, true);
        assert!(rc_1499.use_strict_cbr);
        assert!((40..=70).contains(&rc_1499.quality));

        let rc_4000_hw = compute_rate_control_params(4_000, true);
        assert!(!rc_4000_hw.use_strict_cbr);
        assert_eq!(rc_4000_hw.max_bps, 5_000_000);
        assert_eq!(rc_4000_hw.vbv_buf_bytes, 250_000);

        let rc_4000_sw = compute_rate_control_params(4_000, false);
        assert!(rc_4000_sw.use_strict_cbr);
        assert_eq!(rc_4000_sw.max_bps, 4_400_000);

        // Default GOP must be 30s
        let cfg = EncoderConfig::new(VideoCodec::H264, 640, 360, 10, 150);
        assert_eq!(cfg.gop_seconds, 30);
        assert_eq!(cfg.bitrate_kbps, 150);
    }

    #[test]
    fn still_refine_disabled_below_threshold_and_bounded_above() {
        assert!(compute_still_refine_params(300, true, true).is_none());
        assert!(compute_still_refine_params(2_499, true, true).is_none());
        assert!(compute_still_refine_params(6_000, true, false).is_none());

        let high = compute_still_refine_params(4_000, true, true).expect("allowed at 4000kbps");
        assert!(high.bitrate_bps <= 4_000_000 * 5 / 4);
        assert!(high.max_bps <= 4_000_000 * 5 / 4);
        assert!(high.vbv_buf_bytes <= 512_000);
    }

    #[test]
    fn vfr_sample_timing_clamps_real_deltas_and_preserves_monotonic_pts() {
        let (ts0, dur0, pts1) = compute_vfr_sample_timing(None, 1_000_000, 10, 0);
        assert_eq!(ts0, 0);
        assert_eq!(dur0, 1_000_000); // 100ms at 10fps in 100ns units
        assert_eq!(pts1, 1_000_000);

        // 250ms real delta -> 250ms (2_500_000 100ns)
        let (ts1, dur1, pts2) = compute_vfr_sample_timing(Some(1_000_000), 1_250_000, 60, pts1);
        assert_eq!(ts1, 1_000_000);
        assert_eq!(dur1, 2_500_000);
        assert_eq!(pts2, 3_500_000);

        // Very short delta (2ms) clamps to 10ms (100_000 100ns)
        let (ts2, dur2, pts3) = compute_vfr_sample_timing(Some(1_250_000), 1_252_000, 60, pts2);
        assert_eq!(ts2, pts2);
        assert_eq!(dur2, 100_000);

        // Huge static pause (5s) clamps to 1000ms (10_000_000 100ns)
        let (ts3, dur3, pts4) = compute_vfr_sample_timing(Some(1_252_000), 6_252_000, 60, pts3);
        assert_eq!(ts3, pts3);
        assert_eq!(dur3, 10_000_000);

        // Non-monotonic / repeated timestamp falls back to target_fps duration while keeping PTS monotonic
        let (ts4, dur4, pts5) = compute_vfr_sample_timing(Some(6_252_000), 6_252_000, 20, pts4);
        assert_eq!(ts4, pts4);
        assert_eq!(dur4, 500_000); // 50ms at 20fps
        assert!(pts5 > ts4);
    }

    #[test]
    fn low_bitrate_150kbps_encode_suppresses_still_refine_and_honors_set_bitrate() {
        let mut cap = create_capture_backend("synthetic", None).unwrap();
        cap.initialize().unwrap();
        let cfg = EncoderConfig::new(VideoCodec::H264, 640, 360, 10, 150);
        let mut enc = MfVideoEncoder::new(cfg).expect("low-bitrate H264 encoder init");

        let mut got_kf = false;
        let mut saw_still_flag = false;
        for i in 0..12 {
            let mut f = cap.capture_frame().unwrap().unwrap();
            f.timestamp_us = (i as u64 + 1) * 100_000; // 10fps VFR timestamps
            if i == 6 {
                enc.set_bitrate(100).expect("set_bitrate(100)");
                assert_eq!(enc.config().bitrate_kbps, 100);
            }
            if let Some(pkt) = enc
                .encode_ex(
                    &f,
                    EncodeRequest {
                        force_keyframe: i == 0,
                        still_refine: i == 5,
                    },
                )
                .unwrap()
            {
                if pkt.is_keyframe {
                    got_kf = true;
                }
                if (pkt.flags & VIDEO_FLAG_STILL_REFINE) != 0 {
                    saw_still_flag = true;
                }
            }
        }
        assert!(got_kf, "150kbps low-bitrate encoder must produce keyframe");
        assert!(
            !saw_still_flag,
            "still_refine must be suppressed below STILL_REFINE_MIN_BITRATE_KBPS"
        );
        // Draining any pending outputs must not error
        while enc.drain_pending().unwrap().is_some() {}
    }
}
