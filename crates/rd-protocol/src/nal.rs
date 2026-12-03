//! Annex-B H.264 / HEVC NAL unit scanning & parameter set caching.

pub const NAL_SLICE_NON_IDR: u8 = 1;
pub const NAL_SLICE_IDR: u8 = 5;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalUnit<'a> {
    pub data: &'a [u8],
    pub nal_type: u8,
}

pub fn split_annexb_nals(mut buf: &[u8]) -> Vec<NalUnit<'_>> {
    let mut units = Vec::new();

    let find_start_code = |slice: &[u8]| -> Option<(usize, usize)> {
        let mut i = 0usize;
        while i + 2 < slice.len() {
            if slice[i] == 0 && slice[i + 1] == 0 {
                if slice[i + 2] == 1 {
                    return Some((i, 3));
                }
                if i + 3 < slice.len() && slice[i + 2] == 0 && slice[i + 3] == 1 {
                    return Some((i, 4));
                }
            }
            i += 1;
        }
        None
    };

    let Some((first_sc, first_len)) = find_start_code(buf) else {
        return units;
    };
    buf = &buf[first_sc + first_len..];

    loop {
        if let Some((next_sc, next_len)) = find_start_code(buf) {
            let nal_slice = &buf[..next_sc];
            if let Some(&hdr) = nal_slice.first() {
                units.push(NalUnit {
                    data: nal_slice,
                    nal_type: hdr & 0x1F,
                });
            }
            buf = &buf[next_sc + next_len..];
        } else {
            if let Some(&hdr) = buf.first() {
                units.push(NalUnit {
                    data: buf,
                    nal_type: hdr & 0x1F,
                });
            }
            break;
        }
    }

    units
}

pub fn parse_sps_profile_level(sps_nal: &[u8]) -> Option<[u8; 3]> {
    if sps_nal.len() < 4 || (sps_nal[0] & 0x1F) != NAL_SPS {
        return None;
    }
    Some([sps_nal[1], sps_nal[2], sps_nal[3]])
}

#[derive(Debug, Clone, Default)]
pub struct H264ParamSetCache {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    profile_level: [u8; 3],
}

impl H264ParamSetCache {
    pub fn parameter_sets_annexb(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(sps) = &self.sps {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(sps);
        }
        if let Some(pps) = &self.pps {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(pps);
        }
        out
    }

    pub fn normalize_annexb_frame(&mut self, raw: &[u8]) -> (Vec<u8>, bool, [u8; 3]) {
        let nals = split_annexb_nals(raw);
        let mut has_sps = false;
        let mut has_pps = false;
        let mut is_idr = false;

        for nal in &nals {
            match nal.nal_type {
                NAL_SPS => {
                    has_sps = true;
                    if let Some(pl) = parse_sps_profile_level(nal.data) {
                        self.profile_level = pl;
                    }
                    self.sps = Some(nal.data.to_vec());
                }
                NAL_PPS => {
                    has_pps = true;
                    self.pps = Some(nal.data.to_vec());
                }
                NAL_SLICE_IDR => is_idr = true,
                _ => {}
            }
        }

        if is_idr && (!has_sps || !has_pps) {
            if let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
                let mut out = Vec::with_capacity(8 + sps.len() + pps.len() + raw.len());
                if !has_sps {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(sps);
                }
                if !has_pps {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(pps);
                }
                out.extend_from_slice(raw);
                return (out, true, self.profile_level);
            }
        }

        (raw.to_vec(), is_idr, self.profile_level)
    }
}

pub const HEVC_NAL_BLA_W_LP: u8 = 16;
pub const HEVC_NAL_CRA_NUT: u8 = 21;
pub const HEVC_NAL_VPS: u8 = 32;
pub const HEVC_NAL_SPS: u8 = 33;
pub const HEVC_NAL_PPS: u8 = 34;

#[derive(Debug, Clone, Default)]
pub struct HevcParamSetCache {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl HevcParamSetCache {
    pub fn parameter_sets_annexb(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(vps) = &self.vps {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(vps);
        }
        if let Some(sps) = &self.sps {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(sps);
        }
        if let Some(pps) = &self.pps {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(pps);
        }
        out
    }

    pub fn normalize_annexb_frame(&mut self, raw: &[u8]) -> (Vec<u8>, bool) {
        let nals = split_annexb_nals(raw);
        let mut has_vps = false;
        let mut has_sps = false;
        let mut has_pps = false;
        let mut is_irap = false;

        for nal in &nals {
            if nal.data.len() < 2 {
                continue;
            }
            let hevc_type = (nal.data[0] >> 1) & 0x3F;
            match hevc_type {
                HEVC_NAL_VPS => {
                    has_vps = true;
                    self.vps = Some(nal.data.to_vec());
                }
                HEVC_NAL_SPS => {
                    has_sps = true;
                    self.sps = Some(nal.data.to_vec());
                }
                HEVC_NAL_PPS => {
                    has_pps = true;
                    self.pps = Some(nal.data.to_vec());
                }
                t if (HEVC_NAL_BLA_W_LP..=HEVC_NAL_CRA_NUT).contains(&t) => {
                    is_irap = true;
                }
                _ => {}
            }
        }

        if is_irap && (!has_vps || !has_sps || !has_pps) {
            if let (Some(vps), Some(sps), Some(pps)) = (&self.vps, &self.sps, &self.pps) {
                let mut out = Vec::with_capacity(12 + vps.len() + sps.len() + pps.len() + raw.len());
                if !has_vps {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(vps);
                }
                if !has_sps {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(sps);
                }
                if !has_pps {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(pps);
                }
                out.extend_from_slice(raw);
                return (out, true);
            }
        }

        (raw.to_vec(), is_irap)
    }
}
