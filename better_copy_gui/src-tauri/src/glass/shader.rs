//! 玻璃着色器的 CPU 移植（参考 atrium-desktop 的 glass.hlsl）：
//! 圆角 SDF、边缘折射、RGB 色散、模糊、色调、边缘高光与外部投影。
//! 几何数据按窗口尺寸与圆角缓存，只在窗口尺寸/圆角变化时重建。
//! 性能：拖动窗口时每一帧都会重算，模糊与着色都采用复用缓冲与内部快速路径。

#[derive(Clone, Copy, Default)]
pub struct Geom {
    /// 指向玻璃外侧的单位法线（用于折射偏移与高光方向）
    pub nx: f32,
    pub ny: f32,
    /// 圆角矩形内部覆盖率 0..1（约 1px 抗锯齿）
    pub inside: f32,
    /// 边缘高光权重 0..1（越靠近边界越大）
    pub rim: f32,
    /// 外侧投影不透明度 0..1
    pub shadow: f32,
    /// 到圆角矩形边界的有符号距离（内部为负，边界为 0）
    pub d: f32,
}

pub struct GeomCache {
    pub w: usize,
    pub h: usize,
    pub radius: f32,
    pub margin: f32,
    pub pixels: Vec<Geom>,
}

#[inline]
fn clamp01(v: f32) -> f32 {
    if v < 0.0 { 0.0 } else if v > 1.0 { 1.0 } else { v }
}

#[inline]
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    if (e1 - e0).abs() < 1e-6 {
        return if x < e0 { 0.0 } else { 1.0 };
    }
    let t = clamp01((x - e0) / (e1 - e0));
    t * t * (3.0 - 2.0 * t)
}

/// 构建几何缓存：缓冲尺寸 (w,h)，窗口区域居中，四周留 margin 像素用于外投影采样
pub fn build_geometry(
    w: usize,
    h: usize,
    radius: f32,
    margin: f32,
    shadow_strength: f32,
    edge: f32,
) -> GeomCache {
    let hw = (w as f32 - margin * 2.0) * 0.5;
    let hh = (h as f32 - margin * 2.0) * 0.5;
    let r = radius.clamp(0.0, hw.min(hh).max(0.0));
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let mut pixels = vec![Geom::default(); w * h];
    for y in 0..h {
        let py = y as f32 + 0.5 - cy;
        for x in 0..w {
            let px = x as f32 + 0.5 - cx;
            let qx = px.abs() - (hw - r);
            let qy = py.abs() - (hh - r);
            let ox = qx.max(0.0);
            let oy = qy.max(0.0);
            let outside_len = (ox * ox + oy * oy).sqrt();
            let d = outside_len + qx.max(qy).min(0.0) - r;

            // 法线：由 SDF 梯度得到
            let mut nx;
            let mut ny;
            if outside_len > 1e-4 {
                nx = (ox / outside_len) * px.signum();
                ny = (oy / outside_len) * py.signum();
            } else if qx > qy {
                nx = px.signum();
                ny = 0.0;
            } else {
                nx = 0.0;
                ny = py.signum();
            }
            let nlen = (nx * nx + ny * ny).sqrt();
            if nlen > 1e-4 {
                nx /= nlen;
                ny /= nlen;
            }

            let inside = clamp01(0.5 - d);
            // 高光只集中在很窄的边缘线（约边缘宽度的 35%），保持玻璃整体通透不发雾
            let rim = smoothstep(-edge.max(1.0) * 0.35, -0.5, d) * inside;
            let st = clamp01(1.0 - d / margin.max(1.0));
            let shadow = if d > 0.0 {
                shadow_strength * st * st * 0.55
            } else {
                0.0
            };

            pixels[y * w + x] = Geom {
                nx,
                ny,
                inside,
                rim,
                shadow: clamp01(shadow),
                d,
            };
        }
    }
    GeomCache {
        w,
        h,
        radius: r,
        margin,
        pixels,
    }
}

pub struct RenderParams {
    pub clarity: f32,
    pub refract_px: f32,
    /// 折射作用的边缘带宽（像素）：只在这一圈内发生透镜式偏折，内部保持清晰通透
    pub edge_px: f32,
    pub dispersion: f32,
    pub highlight: f32,
    pub shadow: f32,
    pub tint: [f32; 3],
}

/// 可分离盒式模糊（前缀和，O(n)）；写入调用方复用缓冲 `out` / `tmp`，不重复分配
pub fn box_blur_into(
    src: &[[f32; 3]],
    w: usize,
    h: usize,
    r: usize,
    out: &mut Vec<[f32; 3]>,
    tmp: &mut Vec<[f32; 3]>,
) {
    let n = w * h;
    if r == 0 || w == 0 || h == 0 {
        out.clear();
        out.extend_from_slice(src);
        return;
    }
    tmp.resize(n, [0.0; 3]);
    out.resize(n, [0.0; 3]);

    // 横向
    let mut pr = vec![0.0f32; w + 1];
    let mut pg = vec![0.0f32; w + 1];
    let mut pb = vec![0.0f32; w + 1];
    for y in 0..h {
        let row = y * w;
        pr[0] = 0.0;
        pg[0] = 0.0;
        pb[0] = 0.0;
        for x in 0..w {
            let p = src[row + x];
            pr[x + 1] = pr[x] + p[0];
            pg[x + 1] = pg[x] + p[1];
            pb[x + 1] = pb[x] + p[2];
        }
        for x in 0..w {
            let l = x.saturating_sub(r);
            let rr = (x + r).min(w - 1);
            let inv = 1.0 / (rr - l + 1) as f32;
            tmp[row + x] = [
                (pr[rr + 1] - pr[l]) * inv,
                (pg[rr + 1] - pg[l]) * inv,
                (pb[rr + 1] - pb[l]) * inv,
            ];
        }
    }

    // 纵向
    let mut pr = vec![0.0f32; h + 1];
    let mut pg = vec![0.0f32; h + 1];
    let mut pb = vec![0.0f32; h + 1];
    for x in 0..w {
        pr[0] = 0.0;
        pg[0] = 0.0;
        pb[0] = 0.0;
        for y in 0..h {
            let p = tmp[y * w + x];
            pr[y + 1] = pr[y] + p[0];
            pg[y + 1] = pg[y] + p[1];
            pb[y + 1] = pb[y] + p[2];
        }
        for y in 0..h {
            let t = y.saturating_sub(r);
            let b = (y + r).min(h - 1);
            let inv = 1.0 / (b - t + 1) as f32;
            out[y * w + x] = [
                (pr[b + 1] - pr[t]) * inv,
                (pg[b + 1] - pg[t]) * inv,
                (pb[b + 1] - pb[t]) * inv,
            ];
        }
    }
}

#[inline]
fn sample_bilinear(buf: &[[f32; 3]], w: usize, h: usize, x: f32, y: f32) -> [f32; 3] {
    let x = x.clamp(0.0, (w - 1) as f32);
    let y = y.clamp(0.0, (h - 1) as f32);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let c00 = buf[y0 * w + x0];
    let c10 = buf[y0 * w + x1];
    let c01 = buf[y1 * w + x0];
    let c11 = buf[y1 * w + x1];
    let mut out = [0.0f32; 3];
    for i in 0..3 {
        let a = c00[i] * (1.0 - fx) + c10[i] * fx;
        let b = c01[i] * (1.0 - fx) + c11[i] * fx;
        out[i] = a * (1.0 - fy) + b * fy;
    }
    out
}

/// 把后台缓冲（0..1 RGB）渲染成一帧预乘 BGRA（u32，小端布局为 B,G,R,A）
pub fn render(cache: &GeomCache, blurred: &[[f32; 3]], params: &RenderParams, out: &mut [u32]) {
    let w = cache.w;
    let h = cache.h;
    let light = [-0.45f32, -0.70f32];
    let tint_mix = 1.0 - params.clarity;
    let tm = tint_mix * 0.95 + 0.01;
    let k = params.dispersion * 0.22;
    let has_dispersion = params.dispersion > 0.0005;
    let band_start = -params.edge_px * 1.5;
    let inv_h = 1.0 / h.max(1) as f32;

    for y in 0..h {
        // 顶部光泽按行预计算，避免逐像素 powi
        let sheen_row = params.highlight * 0.025 * (1.0 - (y as f32 + 0.5) * inv_h).powi(4);
        let row = y * w;
        for x in 0..w {
            let idx = row + x;
            let p = cache.pixels[idx];
            if p.inside <= 0.001 {
                // 只有投影（黑色半透明）
                let a = p.shadow;
                if a <= 0.001 {
                    out[idx] = 0;
                } else {
                    let a8 = (a.clamp(0.0, 1.0) * 255.0) as u32;
                    out[idx] = (a8 << 24) | (a8 << 16) | (a8 << 8) | a8;
                }
                continue;
            }

            // 折射偏移：只在边缘带内生效，内部直接取模糊后的像素（无插值、无偏移）
            let band = smoothstep(band_start, 0.0, p.d);
            let strength = params.refract_px * band * p.inside;

            let mut r;
            let mut g;
            let mut b;
            if strength > 0.01 {
                let fx = x as f32 + 0.5;
                let fy = y as f32 + 0.5;
                let ox = p.nx * strength;
                let oy = p.ny * strength;
                let base = sample_bilinear(blurred, w, h, fx + ox, fy + oy);
                if has_dispersion {
                    let cr = sample_bilinear(blurred, w, h, fx + ox * (1.0 + k), fy + oy * (1.0 + k));
                    let cb = sample_bilinear(blurred, w, h, fx + ox * (1.0 - k), fy + oy * (1.0 - k));
                    r = cr[0];
                    g = base[1];
                    b = cb[2];
                } else {
                    r = base[0];
                    g = base[1];
                    b = base[2];
                }
            } else {
                let c = blurred[idx];
                r = c[0];
                g = c[1];
                b = c[2];
            }

            // 轻微提升饱和度（vibrancy）
            let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let boost = 1.0 + 0.10 * p.inside;
            r = (lum + (r - lum) * boost).max(0.0);
            g = (lum + (g - lum) * boost).max(0.0);
            b = (lum + (b - lum) * boost).max(0.0);

            // 色调混合：通透度越高，色调占比越低
            r = (r * (1.0 - tm) + params.tint[0] * tm).clamp(0.0, 1.0);
            g = (g * (1.0 - tm) + params.tint[1] * tm).clamp(0.0, 1.0);
            b = (b * (1.0 - tm) + params.tint[2] * tm).clamp(0.0, 1.0);

            // 边缘高光（朝向光源的上/左边更亮）；内部像素 rim=0 直接跳过
            let mut add = sheen_row * p.inside;
            if p.rim > 0.002 {
                let facing = (p.nx * light[0] + p.ny * light[1]).max(0.0);
                add += params.highlight * p.rim * (0.18 + 0.82 * facing) * 0.70;
            }
            let add = add.clamp(0.0, 1.0);
            if add > 0.0005 {
                r = (r + add * (1.0 - r)).clamp(0.0, 1.0);
                g = (g + add * (1.0 - g)).clamp(0.0, 1.0);
                b = (b + add * (1.0 - b)).clamp(0.0, 1.0);
            }

            let a = p.inside.clamp(0.0, 1.0);
            let r8 = (r * a * 255.0 + 0.5) as u32;
            let g8 = (g * a * 255.0 + 0.5) as u32;
            let b8 = (b * a * 255.0 + 0.5) as u32;
            let a8 = (a * 255.0 + 0.5) as u32;
            out[idx] =
                (a8.min(255) << 24) | (r8.min(255) << 16) | (g8.min(255) << 8) | b8.min(255);
        }
    }
}

/// 计算后台缓冲中央区域的平均亮度（0..1），用于自动文字颜色
pub fn average_luminance(buf_rgb: &[[f32; 3]], w: usize, h: usize, margin: usize) -> f32 {
    if w == 0 || h == 0 {
        return 0.5;
    }
    let x0 = margin.min(w - 1);
    let y0 = margin.min(h - 1);
    let x1 = w.saturating_sub(margin).max(x0 + 1).min(w);
    let y1 = h.saturating_sub(margin).max(y0 + 1).min(h);
    let mut sum = 0.0f64;
    let mut count = 0u64;
    let step = 4usize;
    let mut y = y0;
    while y < y1 {
        let mut x = x0;
        while x < x1 {
            let c = buf_rgb[y * w + x];
            sum += (0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]) as f64;
            count += 1;
            x += step;
        }
        y += step;
    }
    if count == 0 {
        0.5
    } else {
        (sum / count as f64) as f32
    }
}