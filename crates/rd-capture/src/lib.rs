pub mod dxgi_windows;
pub mod synthetic;
pub mod wgc_windows;

use rd_core::DisplayInfo;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("桌面采集访问已丢失 (DXGI_ERROR_ACCESS_LOST)")]
    AccessLost,
    #[error("显示器分辨率已变化")]
    ResolutionChanged,
    #[error("显示器已拔出或不可用: {0}")]
    DisplayDisconnected(String),
    #[error("GPU 驱动已重置")]
    DeviceReset,
    #[error("当前处于锁屏、安全桌面或受保护内容状态")]
    ProtectedOrLocked,
    #[error("采集后端错误: {0}")]
    Backend(String),
}

pub type CaptureResult<T> = std::result::Result<T, CaptureError>;

pub enum FrameSurface {
    #[cfg(target_os = "windows")]
    GpuD3D11 {
        texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
        context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    },
    CpuBgra {
        data: Vec<u8>,
        stride: u32,
    },
}

pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
    pub display_numeric_id: u32,
    pub dirty_area_ratio: f32,
    pub surface: FrameSurface,
}

/// Unified screen capture abstraction matching spec section 6.2.
pub trait ScreenCapture: Send {
    fn initialize(&mut self) -> CaptureResult<()>;
    fn capture_frame(&mut self) -> CaptureResult<Option<CapturedFrame>>;
    fn capture_forced(&mut self) -> CaptureResult<Option<CapturedFrame>> {
        self.capture_frame()
    }
    fn switch_display(&mut self, display_id: &str) -> CaptureResult<()>;
    fn displays(&self) -> CaptureResult<Vec<DisplayInfo>>;
    fn active_display(&self) -> DisplayInfo;
    fn stop(&mut self);
}

pub fn enumerate_displays() -> CaptureResult<Vec<DisplayInfo>> {
    #[cfg(target_os = "windows")]
    {
        dxgi_windows::enumerate_displays()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(vec![DisplayInfo {
            id: "display-0".into(),
            numeric_id: 0,
            name: "Virtual Display".into(),
            adapter_name: "Software".into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            rotation: rd_core::DisplayRotation::Deg0,
            is_primary: true,
            scale_factor: 1.0,
        }])
    }
}

pub fn create_capture_backend(
    backend: &str,
    display_id: Option<&str>,
) -> CaptureResult<Box<dyn ScreenCapture>> {
    match backend.trim().to_ascii_lowercase().as_str() {
        "synthetic" | "test" => Ok(Box::new(synthetic::SyntheticTestCapture::new(1920, 1080, 60))),
        "wgc" => {
            #[cfg(target_os = "windows")]
            {
                let mut wgc = wgc_windows::WgcCapture::new(display_id.map(str::to_string));
                match wgc.initialize() {
                    Ok(()) | Err(CaptureError::ProtectedOrLocked) => return Ok(Box::new(wgc)),
                    Err(_) => {}
                }
            }
            create_dxgi_or_fallback(display_id)
        }
        _ => create_dxgi_or_fallback(display_id),
    }
}

fn create_dxgi_or_fallback(display_id: Option<&str>) -> CaptureResult<Box<dyn ScreenCapture>> {
    #[cfg(target_os = "windows")]
    {
        let mut cap = dxgi_windows::DxgiCapture::new(display_id.map(str::to_string));
        match cap.initialize() {
            Ok(()) => Ok(Box::new(cap)),
            Err(CaptureError::ProtectedOrLocked) => {
                // Keep capturer alive so starting the SYSTEM service or unlocking recovers automatically.
                Ok(Box::new(cap))
            }
            Err(e) => Err(e),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = display_id;
        Ok(Box::new(synthetic::SyntheticTestCapture::new(1920, 1080, 60)))
    }
}
