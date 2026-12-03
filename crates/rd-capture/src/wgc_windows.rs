use rd_core::DisplayInfo;

#[cfg(not(target_os = "windows"))]
use crate::CaptureError;
use crate::{CaptureResult, CapturedFrame, ScreenCapture};

/// Windows Graphics Capture (WGC) secondary engine wrapper (spec section 6.2).
/// Delegates to DXGI Duplication when WGC WinRT window/display picker is not attached.
pub struct WgcCapture {
    target_display: Option<String>,
    #[cfg(target_os = "windows")]
    inner: crate::dxgi_windows::DxgiCapture,
}

impl WgcCapture {
    pub fn new(target_display: Option<String>) -> Self {
        Self {
            target_display: target_display.clone(),
            #[cfg(target_os = "windows")]
            inner: crate::dxgi_windows::DxgiCapture::new(target_display),
        }
    }
}

impl ScreenCapture for WgcCapture {
    fn initialize(&mut self) -> CaptureResult<()> {
        #[cfg(target_os = "windows")]
        {
            self.inner.initialize()
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = &self.target_display;
            Err(CaptureError::Backend("WGC 仅支持 Windows".into()))
        }
    }

    fn capture_frame(&mut self) -> CaptureResult<Option<CapturedFrame>> {
        #[cfg(target_os = "windows")]
        {
            self.inner.capture_frame()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(CaptureError::Backend("WGC 仅支持 Windows".into()))
        }
    }

    fn capture_forced(&mut self) -> CaptureResult<Option<CapturedFrame>> {
        #[cfg(target_os = "windows")]
        {
            self.inner.capture_forced()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(CaptureError::Backend("WGC 仅支持 Windows".into()))
        }
    }

    fn switch_display(&mut self, display_id: &str) -> CaptureResult<()> {
        self.target_display = Some(display_id.to_string());
        #[cfg(target_os = "windows")]
        {
            self.inner.switch_display(display_id)
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(CaptureError::Backend("WGC 仅支持 Windows".into()))
        }
    }

    fn displays(&self) -> CaptureResult<Vec<DisplayInfo>> {
        crate::enumerate_displays()
    }

    fn active_display(&self) -> DisplayInfo {
        #[cfg(target_os = "windows")]
        {
            self.inner.active_display()
        }
        #[cfg(not(target_os = "windows"))]
        {
            DisplayInfo {
                id: "display-0".into(),
                numeric_id: 0,
                name: "Unknown".into(),
                adapter_name: "Unknown".into(),
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                x: 0,
                y: 0,
                rotation: rd_core::DisplayRotation::Deg0,
                is_primary: true,
                scale_factor: 1.0,
            }
        }
    }

    fn stop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            self.inner.stop();
        }
    }
}
