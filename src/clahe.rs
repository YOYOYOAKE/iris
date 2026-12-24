/// Pure-Rust CLAHE (Contrast Limited Adaptive Histogram Equalization)
/// Matching OpenCV `cv2.createCLAHE(clipLimit=2.0, tileGridSize=(8, 8))`.
pub fn apply_clahe(src: &[u8], width: usize, height: usize, clip_limit: f32, tiles_x: usize, tiles_y: usize) -> Vec<u8> {
    assert_eq!(src.len(), width * height);
    let tile_w = (width + tiles_x - 1) / tiles_x;
    let tile_h = (height + tiles_y - 1) / tiles_y;

    let mut luts = vec![[0u8; 256]; tiles_x * tiles_y];

    for ty in 0..tiles_y {
        let y0 = ty * tile_h;
        let y1 = (y0 + tile_h).min(height);
        for tx in 0..tiles_x {
            let x0 = tx * tile_w;
            let x1 = (x0 + tile_w).min(width);
            let area = ((y1 - y0) * (x1 - x0)) as usize;
            if area == 0 {
                continue;
            }

            let mut hist = [0u32; 256];
            for y in y0..y1 {
                let row = &src[y * width + x0..y * width + x1];
                for &p in row {
                    hist[p as usize] += 1;
                }
            }

            // Clip histogram and redistribute excess uniformly
            let limit = ((clip_limit * area as f32) / 256.0).max(1.0) as u32;
            let mut clipped = 0u32;
            for h in hist.iter_mut() {
                if *h > limit {
                    clipped += *h - limit;
                    *h = limit;
                }
            }
            let redist = clipped / 256;
            let residual = (clipped % 256) as usize;
            for h in hist.iter_mut() {
                *h += redist;
            }
            if residual > 0 {
                let step = (256 / residual).max(1);
                let mut left = residual;
                let mut i = 0;
                while left > 0 && i < 256 {
                    hist[i] += 1;
                    left -= 1;
                    i += step;
                }
            }

            // Build CDF -> [0, 255] LUT
            let mut cdf = 0u32;
            let scale = 255.0 / area as f32;
            let lut = &mut luts[ty * tiles_x + tx];
            for i in 0..256 {
                cdf += hist[i];
                lut[i] = (cdf as f32 * scale).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    // Bilinear interpolation across tile centers
    let mut dst = vec![0u8; width * height];
    let inv_tw = 1.0 / tile_w as f32;
    let inv_th = 1.0 / tile_h as f32;
    for y in 0..height {
        let fy = (y as f32 + 0.5) * inv_th - 0.5;
        let ty1 = fy.floor();
        let wy = fy - ty1;
        let iy0 = ty1.clamp(0.0, (tiles_y - 1) as f32) as usize;
        let iy1 = (ty1 + 1.0).clamp(0.0, (tiles_y - 1) as f32) as usize;

        for x in 0..width {
            let fx = (x as f32 + 0.5) * inv_tw - 0.5;
            let tx1 = fx.floor();
            let wx = fx - tx1;
            let ix0 = tx1.clamp(0.0, (tiles_x - 1) as f32) as usize;
            let ix1 = (tx1 + 1.0).clamp(0.0, (tiles_x - 1) as f32) as usize;

            let v = src[y * width + x] as usize;
            let tl = luts[iy0 * tiles_x + ix0][v] as f32;
            let tr = luts[iy0 * tiles_x + ix1][v] as f32;
            let bl = luts[iy1 * tiles_x + ix0][v] as f32;
            let br = luts[iy1 * tiles_x + ix1][v] as f32;

            let top = tl + (tr - tl) * wx;
            let bot = bl + (br - bl) * wx;
            let val = top + (bot - top) * wy;
            dst[y * width + x] = val.round().clamp(0.0, 255.0) as u8;
        }
    }
    dst
}
