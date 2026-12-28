//! 0.29 仿真链路：渲染 → 合成截屏（缩放/模糊/噪声）→ 定位 → 解码

use optrans::decoder::locate::locate_frame_all_with_diag;
use optrans::protocol::decode::{decode_control, decode_data};
use optrans::protocol::frame::{ControlFrame, Phase, Tile};
use optrans::protocol::probe::Params;
use optrans::protocol::render::{geometry, guide_geometry, render_control, render_data};

fn compose(
    frame: &[u8],
    fw: usize,
    fh: usize,
    cw: usize,
    ch: usize,
    ox: usize,
    oy: usize,
) -> Vec<u8> {
    let mut canvas = vec![0u8; cw * ch * 4];
    for i in 3..canvas.len() {
        if i % 4 == 3 {
            canvas[i] = 255;
        }
    }
    for y in 0..fh {
        let src = &frame[y * fw * 4..(y + 1) * fw * 4];
        let dst_start = ((y + oy) * cw + ox) * 4;
        canvas[dst_start..dst_start + fw * 4].copy_from_slice(src);
    }
    canvas
}

fn scale_nearest(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut out = vec![0u8; dw * dh * 4];
    for y in 0..dh {
        let sy = y * sh / dh;
        for x in 0..dw {
            let sx = x * sw / dw;
            let si = (sy * sw + sx) * 4;
            let di = (y * dw + x) * 4;
            out[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    out
}

fn scale_bilinear(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut out = vec![0u8; dw * dh * 4];
    for y in 0..dh {
        let fy = (y as f64 + 0.5) * sh as f64 / dh as f64 - 0.5;
        let y0 = fy.floor().max(0.0) as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = (fy - y0 as f64).clamp(0.0, 1.0);
        for x in 0..dw {
            let fx = (x as f64 + 0.5) * sw as f64 / dw as f64 - 0.5;
            let x0 = fx.floor().max(0.0) as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = (fx - x0 as f64).clamp(0.0, 1.0);
            for c in 0..3 {
                let p00 = src[(y0 * sw + x0) * 4 + c] as f64;
                let p01 = src[(y0 * sw + x1) * 4 + c] as f64;
                let p10 = src[(y1 * sw + x0) * 4 + c] as f64;
                let p11 = src[(y1 * sw + x1) * 4 + c] as f64;
                let v = p00 * (1.0 - wx) * (1.0 - wy)
                    + p01 * wx * (1.0 - wy)
                    + p10 * (1.0 - wx) * wy
                    + p11 * wx * wy;
                out[(y * dw + x) * 4 + c] = v.round().clamp(0.0, 255.0) as u8;
            }
            out[(y * dw + x) * 4 + 3] = 255;
        }
    }
    out
}

fn box_blur(img: &mut [u8], w: usize, h: usize) {
    let src = img.to_vec();
    for y in 0..h {
        for x in 0..w {
            for c in 0..3 {
                let mut sum = 0u32;
                let mut n = 0u32;
                for dy in -1i32..=1 {
                    for dx in -1i32..=1 {
                        let yy = y as i32 + dy;
                        let xx = x as i32 + dx;
                        if yy >= 0 && yy < h as i32 && xx >= 0 && xx < w as i32 {
                            sum += src[(yy as usize * w + xx as usize) * 4 + c] as u32;
                            n += 1;
                        }
                    }
                }
                img[(y * w + x) * 4 + c] = (sum / n) as u8;
            }
        }
    }
}

fn add_noise(img: &mut [u8], amp: i32) {
    let mut state = 0x1234_5678u32;
    for chunk in img.chunks_exact_mut(4) {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        let n = (state % (amp as u32 * 2 + 1)) as i32 - amp;
        for c in 0..3 {
            chunk[c] = (chunk[c] as i32 + n).clamp(0, 255) as u8;
        }
    }
}

fn find_control(canvas: &[u8], w: i32, h: i32) -> Option<ControlFrame> {
    let locs = locate_frame_all_with_diag(canvas, w, h);
    for (loc, _) in locs.iter().take(8) {
        if let Ok(cf) = decode_control(canvas, w, h, loc) {
            return Some(cf);
        }
    }
    None
}

#[test]
fn control_frame_survives_screenshot_noise() {
    let area = (600, 480);
    let cf = ControlFrame::new(
        Phase::Handshake,
        (0..120u8).map(|i| i.wrapping_mul(7)).collect(),
    );
    let pixels = render_control(&cf, 1, area).unwrap();
    let geo = guide_geometry(area).unwrap();
    let (fw, fh) = geo.frame_px();
    let (cw, ch) = (740, 660);
    let mut canvas = compose(&pixels, fw as usize, fh as usize, cw, ch, 70, 90);
    box_blur(&mut canvas, cw, ch);
    add_noise(&mut canvas, 6);

    let parsed = find_control(&canvas, cw as i32, ch as i32).expect("未解出控制帧");
    assert_eq!(parsed, cf);
}

#[test]
fn control_frame_survives_fractional_scale() {
    let area = (600, 480);
    let cf = ControlFrame::new(Phase::Commit, vec![3, 1, 4, 1, 5, 9]);
    let pixels = render_control(&cf, 1, area).unwrap();
    let geo = guide_geometry(area).unwrap();
    let (fw, fh) = geo.frame_px();
    // 0.8 倍缩放：模块从 4px 变 3.2px
    let (sw, sh) = ((fw as f64 * 0.8) as usize, (fh as f64 * 0.8) as usize);
    let scaled = scale_nearest(&pixels, fw as usize, fh as usize, sw, sh);
    let (cw, ch) = (640, 560);
    let mut canvas = compose(&scaled, sw, sh, cw, ch, 60, 80);
    // 3.2px 模块下 3×3 模糊会跨到相邻模块，只加轻微噪声
    add_noise(&mut canvas, 3);

    let parsed = find_control(&canvas, cw as i32, ch as i32).expect("缩放后未解出控制帧");
    assert_eq!(parsed, cf);
}

#[test]
fn control_frame_survives_half_scale_sparse_frame() {
    // 真实场景：远程桌面窗口把 1920x1080 缩到约一半显示，模块 ~2.1px，
    // locate 的 modules_w 会偏 ~28 模块；握手帧数据极少、大面积留白，
    // 格式区偏移采样落进空白会报「假帧」——必须继续做几何搜索。
    let area = (1880, 1014);
    let cf = ControlFrame::new(Phase::Handshake, vec![0x5Au8; 100]);
    let pixels = render_control(&cf, 1, area).unwrap();
    let geo = guide_geometry(area).unwrap();
    let (fw, fh) = geo.frame_px();
    let (sw, sh) = ((fw as f64 * 0.53) as usize, (fh as f64 * 0.53) as usize);
    let scaled = scale_nearest(&pixels, fw as usize, fh as usize, sw, sh);
    let (cw, ch) = (2560, 1600);
    let mut canvas = compose(&scaled, sw, sh, cw, ch, (cw - sw) / 2, (ch - sh) / 2);
    add_noise(&mut canvas, 2);

    let parsed = find_control(&canvas, cw as i32, ch as i32).expect("半缩放后未解出控制帧");
    assert_eq!(parsed, cf);
}

#[test]
fn control_frame_survives_upscale_and_blur() {
    // 真实场景：Horizon 窗口把帧放大 ~1.07x 显示在 Retina 屏，视频压缩带来
    // 轻微模糊与噪声；非整数缩放使模块中心偏 ~1px，需靠采样网格平移重试。
    let area = (1880, 1014);
    let cf = ControlFrame::new(
        Phase::Handshake,
        (0..100u8).map(|i| i.wrapping_mul(37)).collect(),
    );
    let pixels = render_control(&cf, 1, area).unwrap();
    let geo = guide_geometry(area).unwrap();
    let (fw, fh) = geo.frame_px();
    let (sw, sh) = ((fw as f64 * 1.07) as usize, (fh as f64 * 1.07) as usize);
    let scaled = scale_nearest(&pixels, fw as usize, fh as usize, sw, sh);
    let (cw, ch) = (2560, 1600);
    let mut canvas = compose(&scaled, sw, sh, cw, ch, (cw - sw) / 2, (ch - sh) / 2);
    box_blur(&mut canvas, cw, ch);
    add_noise(&mut canvas, 6);

    let parsed = find_control(&canvas, cw as i32, ch as i32).expect("放大+模糊后未解出控制帧");
    assert_eq!(parsed, cf);
}

#[test]
fn control_frame_survives_gamma_distortion() {
    // 真实场景：屏幕截屏经色彩管理/视频 gamma 转换后，8 级灰度不再等距
    // （低电平被压紧），旧阈值拟合按理想等距位置给簇编号会错位，控制帧
    // 魔数整体错乱。判界必须取相邻实测簇心中点。
    let area = (600, 480);
    let cf = ControlFrame::new(
        Phase::Handshake,
        (0..109u8).map(|i| i.wrapping_mul(13)).collect(),
    );
    let pixels = render_control(&cf, 1, area).unwrap();
    let geo = guide_geometry(area).unwrap();
    let (fw, fh) = geo.frame_px();
    let (sw, sh) = ((fw as f64 * 1.65) as usize, (fh as f64 * 1.65) as usize);
    for gamma in [0.6f64, 1.5] {
        let mut scaled = scale_nearest(&pixels, fw as usize, fh as usize, sw, sh);
        for c in scaled.chunks_exact_mut(4) {
            for k in 0..3 {
                let v = c[k] as f64 / 255.0;
                c[k] = (255.0 * v.powf(gamma)).round().clamp(0.0, 255.0) as u8;
            }
        }
        let (cw, ch) = (1200, 1000);
        let mut canvas = compose(&scaled, sw, sh, cw, ch, (cw - sw) / 2, (ch - sh) / 2);
        box_blur(&mut canvas, cw, ch);
        add_noise(&mut canvas, 4);
        let parsed = find_control(&canvas, cw as i32, ch as i32).expect("gamma 畸变后未解出控制帧");
        assert_eq!(parsed, cf, "gamma={gamma}");
    }
}

#[test]
fn eight_level_live_like_data_frame_survives_compression_noise() {
    // 实测 Horizon 视频流：4px 模块（2x 显示为 8px）下 8 级灰度间隔被压到 ~25、
    // 模块采样噪声 σ≈4.5（波动 ±14），单 tile 无纠错必坏 CRC。
    // 数据帧恢复 RS(255,217) 帧内纠错后，8 级灰度仍应稳定还原 30KB tile。
    let area = (1668u32, 944u32);
    let params = Params::new(4, 8);
    let symbol_size = 30720u16;
    let wire = optrans::protocol::frame::symbol_wire_len(symbol_size);
    let tile = Tile {
        session_tag: 0x0959,
        volume_id: 0,
        source_block: 0,
        first_symbol: 0,
        count: 1,
        symbols: (0..wire).map(|i| (i * 13 + 7) as u8).collect(),
    };
    let payload = tile.encode();
    let pixels = render_data(&payload, 0, area, &params).unwrap();
    let geo = geometry(area, 4).unwrap();
    let (fw, fh) = geo.frame_px();
    let (sw, sh) = ((fw as f64 * 2.02) as usize, (fh as f64 * 2.02) as usize);
    let mut scaled = scale_bilinear(&pixels, fw as usize, fh as usize, sw, sh);
    // 模拟截屏色彩压缩：动态范围压到 78..251（实测 8 级间距被压到 ~25）
    for c in scaled.chunks_exact_mut(4) {
        for k in 0..3 {
            let v = c[k] as f64 / 255.0;
            c[k] = (78.0 + 173.0 * v).round().clamp(0.0, 255.0) as u8;
        }
    }
    add_noise(&mut scaled, 10);
    let (cw, ch) = (3420usize, 2224usize);
    let canvas = compose(&scaled, sw, sh, cw, ch, 42, 260);
    let locs = locate_frame_all_with_diag(&canvas, cw as i32, ch as i32);
    let mut ok = false;
    for (loc, _) in locs.iter().take(8) {
        if let Ok(d) = decode_data(&canvas, cw as i32, ch as i32, loc, 8, wire) {
            if !d.tiles.is_empty() {
                assert_eq!(d.tiles[0].symbols, tile.symbols);
                ok = true;
                break;
            }
        }
    }
    assert!(ok, "8 级大数据帧（RS 纠错）解码失败");
}

#[test]
fn large_data_frame_survives_gamma_and_blur() {
    // 8px 模块（4px 引导参数 × 2 倍显示）+ gamma + 视频模糊：
    // 5×5 采样窗越界会污染灰度，靠 RS(255,217) 纠错兜底
    let area = (1668u32, 944u32);
    let params = Params::new(4, 8);
    let symbol_size = 30720u16;
    let wire = optrans::protocol::frame::symbol_wire_len(symbol_size);
    let tile = Tile {
        session_tag: 0x1234,
        volume_id: 0,
        source_block: 0,
        first_symbol: 0,
        count: 1,
        symbols: (0..wire).map(|i| (i * 7 + 3) as u8).collect(),
    };
    let payload = tile.encode();
    let pixels = render_data(&payload, 0, area, &params).unwrap();
    let geo = geometry(area, 4).unwrap();
    let (fw, fh) = geo.frame_px();
    let (sw, sh) = ((fw as f64 * 2.02) as usize, (fh as f64 * 2.02) as usize);
    let mut scaled = scale_bilinear(&pixels, fw as usize, fh as usize, sw, sh);
    box_blur(&mut scaled, sw, sh);
    add_noise(&mut scaled, 3);
    for gamma in [0.6f64, 1.5] {
        let mut g = scaled.clone();
        for c in g.chunks_exact_mut(4) {
            for k in 0..3 {
                let v = c[k] as f64 / 255.0;
                c[k] = (255.0 * v.powf(gamma)).round().clamp(0.0, 255.0) as u8;
            }
        }
        let (cw, ch) = (3420usize, 2224usize);
        let canvas = compose(&g, sw, sh, cw, ch, 42, 260);
        let locs = locate_frame_all_with_diag(&canvas, cw as i32, ch as i32);
        let mut ok = false;
        for (loc, _) in locs.iter().take(8) {
            if let Ok(d) = decode_data(&canvas, cw as i32, ch as i32, loc, 8, wire) {
                if !d.tiles.is_empty() {
                    assert_eq!(d.tiles[0].symbols, tile.symbols);
                    ok = true;
                    break;
                }
            }
        }
        assert!(ok, "gamma={gamma} 大数据帧解不出 tile");
    }
}

#[test]
fn data_frame_survives_one_pixel_locator_offset() {
    // 定位中心偏 1px 时 5×5 窗口会采到邻模块：解码端按 ±1px 平移候选
    // 配合 RS 纠错应能还原 tile。
    let area = (600u32, 480u32);
    let params = Params::new(4, 8);
    let tile = Tile {
        session_tag: 0x5170,
        volume_id: 0,
        source_block: 0,
        first_symbol: 0,
        count: 1,
        symbols: (0..68u8).map(|i| i.wrapping_mul(29)).collect(),
    };
    let payload = tile.encode();
    let pixels = render_data(&payload, 0, area, &params).unwrap();
    let geo = geometry(area, 4).unwrap();
    let (fw, fh) = geo.frame_px();
    let (sw, sh) = (fw as usize * 2, fh as usize * 2);
    let scaled = scale_bilinear(&pixels, fw as usize, fh as usize, sw, sh);
    let (cw, ch) = (1400usize, 1100usize);
    let canvas = compose(&scaled, sw, sh, cw, ch, 70, 90);
    let locs = locate_frame_all_with_diag(&canvas, cw as i32, ch as i32);
    let mut ok = false;
    for (loc, _) in locs.iter().take(8) {
        let mut shifted = loc.clone();
        for f in [&mut shifted.tl, &mut shifted.tr, &mut shifted.bl] {
            f.center_x += 1.0;
        }
        if let Ok(d) = decode_data(&canvas, cw as i32, ch as i32, &shifted, 8, 68) {
            if !d.tiles.is_empty() {
                assert_eq!(d.tiles[0], tile);
                ok = true;
                break;
            }
        }
    }
    assert!(ok, "定位偏移 1px 时数据帧解码失败");
}

#[test]
fn data_frame_tiles_survive_screenshot_noise() {
    let area = (600, 480);
    let params = Params::new(4, 8);
    let tiles: Vec<Tile> = (0..3u16)
        .map(|b| Tile {
            session_tag: 0x4F32,
            volume_id: 0,
            source_block: b,
            first_symbol: b as u32 * 10,
            count: 1,
            symbols: (0..68u8).map(|i| i ^ b as u8).collect(),
        })
        .collect();
    let payload: Vec<u8> = tiles.iter().flat_map(|t| t.encode()).collect();
    let pixels = render_data(&payload, 2, area, &params).unwrap();
    let geo = geometry(area, 4).unwrap();
    let (fw, fh) = geo.frame_px();
    let (cw, ch) = (740, 660);
    let mut canvas = compose(&pixels, fw as usize, fh as usize, cw, ch, 70, 90);
    box_blur(&mut canvas, cw, ch);
    add_noise(&mut canvas, 6);

    let locs = locate_frame_all_with_diag(&canvas, cw as i32, ch as i32);
    let mut decoded = None;
    for (loc, _) in locs.iter().take(8) {
        if let Ok(d) = decode_data(&canvas, cw as i32, ch as i32, loc, 8, 68) {
            if !d.tiles.is_empty() {
                decoded = Some(d);
                break;
            }
        }
    }
    let d = decoded.expect("未解出数据帧");
    assert_eq!(d.tiles, tiles);
    assert_eq!(d.bad_tiles, 0);
}
