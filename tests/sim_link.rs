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
