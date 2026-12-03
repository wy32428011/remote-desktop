use rd_core::{monotonic_us, DisplayInfo, DisplayRotation};

use crate::{CaptureResult, CapturedFrame, FrameSurface, ScreenCapture};

/// High-contrast animated synthetic frame generator for single-machine dual-instance testing
/// and capture-free encoder benchmarks (avoids recursive capture mirrors).
pub struct SyntheticTestCapture {
    width: u32,
    height: u32,
    fps: u32,
    frame_seq: u64,
    active: bool,
    buf: Vec<u8>,
}

impl SyntheticTestCapture {
    pub fn new(width: u32, height: u32, fps: u32) -> Self {
        let w = (width & !1).max(64);
        let h = (height & !1).max(64);
        Self {
            width: w,
            height: h,
            fps: fps.max(15),
            frame_seq: 0,
            active: true,
            buf: vec![0u8; (w as usize) * (h as usize) * 4],
        }
    }

    fn render_pattern(&mut self) {
        let w = self.width as usize;
        let h = self.height as usize;
        let shift = (self.frame_seq as usize * 17) % w.max(1);

        for y in 0..h {
            let row_off = y * w * 4;
            let bar = ((y / 32) % 3) as u8;
            for x in 0..w {
                let px = row_off + x * 4;
                let moving = ((x + shift) % 160) < 28;
                let (b, g, r) = if moving {
                    (240, 210, 40) // Moving cyan-gold bar
                } else {
                    match bar {
                        0 => (28, 32, 42),
                        1 => (38, 46, 58),
                        _ => (22, 26, 34),
                    }
                };
                self.buf[px] = b;
                self.buf[px + 1] = g;
                self.buf[px + 2] = r;
                self.buf[px + 3] = 255;
            }
        }
        self.frame_seq = self.frame_seq.wrapping_add(1);
    }
}

impl ScreenCapture for SyntheticTestCapture {
    fn initialize(&mut self) -> CaptureResult<()> {
        self.active = true;
        Ok(())
    }

    fn capture_frame(&mut self) -> CaptureResult<Option<CapturedFrame>> {
        if !self.active {
            return Ok(None);
        }
        self.render_pattern();
        Ok(Some(CapturedFrame {
            width: self.width,
            height: self.height,
            timestamp_us: monotonic_us(),
            display_numeric_id: 0,
            dirty_area_ratio: 0.25,
            surface: FrameSurface::CpuBgra {
                data: self.buf.clone(),
                stride: self.width * 4,
            },
        }))
    }

    fn switch_display(&mut self, _display_id: &str) -> CaptureResult<()> {
        Ok(())
    }

    fn displays(&self) -> CaptureResult<Vec<DisplayInfo>> {
        Ok(vec![self.active_display()])
    }

    fn active_display(&self) -> DisplayInfo {
        DisplayInfo {
            id: "synthetic-0".into(),
            numeric_id: 0,
            name: "Synthetic Test Display".into(),
            adapter_name: "Synthetic Generator".into(),
            width: self.width,
            height: self.height,
            refresh_hz: self.fps,
            x: 0,
            y: 0,
            rotation: DisplayRotation::Deg0,
            is_primary: true,
            scale_factor: 1.0,
        }
    }

    fn stop(&mut self) {
        self.active = false;
    }
}
