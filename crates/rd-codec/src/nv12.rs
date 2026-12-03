pub fn bgra_to_nv12(bgra: &[u8], src_stride: usize, width: usize, height: usize, out_nv12: &mut Vec<u8>) {
    let w = width & !1;
    let h = height & !1;
    let y_size = w * h;
    let uv_size = y_size / 2;
    out_nv12.resize(y_size + uv_size, 0);

    let (y_plane, uv_plane) = out_nv12.split_at_mut(y_size);

    for row in (0..h).step_by(2) {
        let r0_off = row * src_stride;
        let r1_off = (row + 1) * src_stride;
        let (y0_row, y1_row) = y_plane[row * w..(row + 2) * w].split_at_mut(w);
        let uv_row = &mut uv_plane[(row / 2) * w..(row / 2 + 1) * w];

        for col in (0..w).step_by(2) {
            let p00 = r0_off + col * 4;
            let p01 = p00 + 4;
            let p10 = r1_off + col * 4;
            let p11 = p10 + 4;

            let (b00, g00, r00) = (bgra[p00] as i32, bgra[p00 + 1] as i32, bgra[p00 + 2] as i32);
            let (b01, g01, r01) = (bgra[p01] as i32, bgra[p01 + 1] as i32, bgra[p01 + 2] as i32);
            let (b10, g10, r10) = (bgra[p10] as i32, bgra[p10 + 1] as i32, bgra[p10 + 2] as i32);
            let (b11, g11, r11) = (bgra[p11] as i32, bgra[p11 + 1] as i32, bgra[p11 + 2] as i32);

            y0_row[col] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y0_row[col + 1] = (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y1_row[col] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y1_row[col + 1] = (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16).clamp(16, 235) as u8;

            let r_avg = (r00 + r01 + r10 + r11) >> 2;
            let g_avg = (g00 + g01 + g10 + g11) >> 2;
            let b_avg = (b00 + b01 + b10 + b11) >> 2;

            let u = (((-26 * r_avg - 86 * g_avg + 112 * b_avg + 128) >> 8) + 128).clamp(16, 240) as u8;
            let v = (((112 * r_avg - 102 * g_avg - 10 * b_avg + 128) >> 8) + 128).clamp(16, 240) as u8;

            uv_row[col] = u;
            uv_row[col + 1] = v;
        }
    }
}

pub fn bgra_to_nv12_scaled(
    bgra: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    out_nv12: &mut Vec<u8>,
) {
    let sw = (src_w & !1).max(2);
    let sh = (src_h & !1).max(2);
    let dw = (dst_w & !1).max(2);
    let dh = (dst_h & !1).max(2);
    if sw == dw && sh == dh {
        bgra_to_nv12(bgra, src_stride, sw, sh, out_nv12);
        return;
    }

    let y_size = dw * dh;
    let uv_size = y_size / 2;
    out_nv12.resize(y_size + uv_size, 0);
    let (y_plane, uv_plane) = out_nv12.split_at_mut(y_size);

    let x_map: Vec<(usize, usize)> = (0..dw)
        .map(|dx| {
            let x0 = ((dx * sw) / dw).min(sw - 1);
            let x1 = (x0 + 1).min(sw - 1);
            (x0 * 4, x1 * 4)
        })
        .collect();
    let y_map: Vec<(usize, usize)> = (0..dh)
        .map(|dy| {
            let y0 = ((dy * sh) / dh).min(sh - 1);
            let y1 = (y0 + 1).min(sh - 1);
            (y0 * src_stride, y1 * src_stride)
        })
        .collect();

    let sample_box = |y0: usize, y1: usize, x0: usize, x1: usize| -> (i32, i32, i32) {
        let a = y0 + x0;
        let b = y0 + x1;
        let c = y1 + x0;
        let d = y1 + x1;
        let bv = (bgra[a] as i32 + bgra[b] as i32 + bgra[c] as i32 + bgra[d] as i32 + 2) >> 2;
        let gv = (bgra[a + 1] as i32 + bgra[b + 1] as i32 + bgra[c + 1] as i32 + bgra[d + 1] as i32 + 2) >> 2;
        let rv = (bgra[a + 2] as i32 + bgra[b + 2] as i32 + bgra[c + 2] as i32 + bgra[d + 2] as i32 + 2) >> 2;
        (bv, gv, rv)
    };

    for row in (0..dh).step_by(2) {
        let (r0a, r0b) = y_map[row];
        let (r1a, r1b) = y_map[row + 1];
        let (y0_row, y1_row) = y_plane[row * dw..(row + 2) * dw].split_at_mut(dw);
        let uv_row = &mut uv_plane[(row / 2) * dw..(row / 2 + 1) * dw];

        for col in (0..dw).step_by(2) {
            let (x0a, x0b) = x_map[col];
            let (x1a, x1b) = x_map[col + 1];

            let (b00, g00, r00) = sample_box(r0a, r0b, x0a, x0b);
            let (b01, g01, r01) = sample_box(r0a, r0b, x1a, x1b);
            let (b10, g10, r10) = sample_box(r1a, r1b, x0a, x0b);
            let (b11, g11, r11) = sample_box(r1a, r1b, x1a, x1b);

            y0_row[col] = (((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y0_row[col + 1] = (((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y1_row[col] = (((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16).clamp(16, 235) as u8;
            y1_row[col + 1] = (((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16).clamp(16, 235) as u8;

            let r_avg = (r00 + r01 + r10 + r11) >> 2;
            let g_avg = (g00 + g01 + g10 + g11) >> 2;
            let b_avg = (b00 + b01 + b10 + b11) >> 2;

            let u = (((-26 * r_avg - 86 * g_avg + 112 * b_avg + 128) >> 8) + 128).clamp(16, 240) as u8;
            let v = (((112 * r_avg - 102 * g_avg - 10 * b_avg + 128) >> 8) + 128).clamp(16, 240) as u8;

            uv_row[col] = u;
            uv_row[col + 1] = v;
        }
    }
}
