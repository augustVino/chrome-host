//! 实例色标图案（纯计算、零平台依赖，全平台可编译/单测）。
//!
//! 用途：Windows 任务栏/开始菜单 ICO、macOS `.app` 的 icns。图案为「白色描边的
//! 环境色圆环」——16px 小尺寸下仍能靠色相与环境区分，不依赖字体渲染。
//! ICO 用未压缩 32bpp BMP DIB 编码（兼容性最好，无需新依赖），PNG 供 iconutil 生成 icns。

/// Windows ICO 内包含的尺寸档（小图标到 256 大图标）
#[cfg_attr(not(windows), allow(dead_code))]
pub const ICO_SIZES: [u32; 6] = [16, 32, 48, 64, 128, 256];

/// 生成指定尺寸的色标 RGBA 图：透明背景 + 白色外环 + 环境色内环。
pub fn render_badge_rgba(size: u32, rgb: (u8, u8, u8)) -> image::RgbaImage {
    let (r, g, b) = rgb;
    let mut img = image::RgbaImage::new(size, size);
    let c = (size as f64 - 1.0) / 2.0;
    let outer = size as f64 * 0.48;
    let inner = size as f64 * 0.30;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f64 - c;
            let dy = y as f64 - c;
            let d = (dx * dx + dy * dy).sqrt();
            let pixel = if d <= outer && d >= inner {
                // 白色描边带（最外圈）与环境色主体（内圈）
                if d >= outer - size as f64 * 0.08 {
                    image::Rgba([255, 255, 255, 255])
                } else {
                    image::Rgba([r, g, b, 255])
                }
            } else if d < inner {
                image::Rgba([r, g, b, 255])
            } else {
                image::Rgba([0, 0, 0, 0])
            };
            img.put_pixel(x, y, pixel);
        }
    }
    img
}

/// 生成指定尺寸的 PNG 字节（供 iconutil 组装 icns）
pub fn build_badge_png(size: u32, rgb: (u8, u8, u8)) -> Result<Vec<u8>, String> {
    let img = render_badge_rgba(size, rgb);
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|e| format!("色标 PNG 编码失败（{size}px）: {e}"))?;
    Ok(out.into_inner())
}

/// 把单尺寸 RGBA 图编码为 ICO 内的 BMP DIB 条目：
/// `BITMAPINFOHEADER(40)` + BGRA 像素（自底向上）+ AND 掩码（全 0，按 4 字节对齐）。
#[cfg_attr(not(windows), allow(dead_code))]
fn encode_ico_dib(img: &image::RgbaImage) -> Vec<u8> {
    let w = img.width();
    let h = img.height();
    let mut out = Vec::with_capacity(40 + (w * h * 4) as usize + ((h * ((w + 31) / 32 * 4)) as usize));
    // BITMAPINFOHEADER
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(w as i32).to_le_bytes()); // biWidth
    out.extend_from_slice(&((h as i32) * 2).to_le_bytes()); // biHeight = XOR + AND
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&0u32.to_le_bytes()); // biSizeImage（BI_RGB 可为 0）
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
    // 像素：bottom-up，BGRA
    for y in (0..h).rev() {
        for x in 0..w {
            let p = img.get_pixel(x, y);
            out.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
    }
    // AND 掩码：每行补齐 4 字节，全 0（透明度由 alpha 通道表达）
    let mask_stride = ((w + 31) / 32) * 4;
    out.extend(std::iter::repeat(0u8).take((mask_stride * h) as usize));
    out
}

/// 组装多尺寸 ICO（ICONDIR + ICONDIRENTRY[] + 各尺寸 DIB）。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn build_badge_ico(rgb: (u8, u8, u8)) -> Vec<u8> {
    let images: Vec<(u32, Vec<u8>)> = ICO_SIZES
        .iter()
        .map(|&size| (size, encode_ico_dib(&render_badge_rgba(size, rgb))))
        .collect();

    let count = images.len() as u16;
    let header_len = 6 + 16 * images.len();
    let mut out = Vec::with_capacity(header_len + images.iter().map(|(_, d)| d.len()).sum::<usize>());
    // ICONDIR
    out.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    out.extend_from_slice(&1u16.to_le_bytes()); // idType = 1 (ICO)
    out.extend_from_slice(&count.to_le_bytes());
    // ICONDIRENTRY index 先占位，数据按序跟在目录后
    let mut offset = header_len as u32;
    let mut entries = Vec::with_capacity(images.len());
    for (size, data) in &images {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 }; // 256 在 ICO 目录里记 0
        entries.push((dim, dim, data.len() as u32, offset));
        offset += data.len() as u32;
    }
    for (w, h, size, off) in entries {
        out.push(w);
        out.push(h);
        out.push(0); // bColorCount
        out.push(0); // bReserved
        out.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        out.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&off.to_le_bytes());
    }
    for (_, data) in &images {
        out.extend_from_slice(data);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16_at(b: &[u8], i: usize) -> u16 {
        u16::from_le_bytes([b[i], b[i + 1]])
    }
    fn u32_at(b: &[u8], i: usize) -> u32 {
        u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
    }

    /// ICO 头/目录/偏移全部合法，各条目 DIB 头宽高与 32bpp 结构正确
    #[test]
    fn ico_bytes_structure_is_valid() {
        let ico = build_badge_ico((0x6c, 0x71, 0xe0));
        assert!(ico.len() > 100);
        assert_eq!(u16_at(&ico, 0), 0, "reserved");
        assert_eq!(u16_at(&ico, 2), 1, "type=ICO");
        assert_eq!(u16_at(&ico, 4), ICO_SIZES.len() as u16);

        let mut expected_offset = 6 + 16 * ICO_SIZES.len();
        for (i, &size) in ICO_SIZES.iter().enumerate() {
            let e = 6 + i * 16;
            let w = ico[e] as u32;
            let h = ico[e + 1] as u32;
            let expect_dim = if size >= 256 { 0 } else { size };
            assert_eq!(w, expect_dim, "entry {i} width");
            assert_eq!(h, expect_dim, "entry {i} height");
            assert_eq!(ico[e + 2], 0, "colorCount");
            assert_eq!(u16_at(&ico, e + 4), 1, "planes");
            assert_eq!(u16_at(&ico, e + 6), 32, "bpp");
            let bytes = u32_at(&ico, e + 8) as usize;
            let offset = u32_at(&ico, e + 12) as usize;
            assert_eq!(offset, expected_offset, "entry {i} 数据紧接目录且连续");
            assert!(offset + bytes <= ico.len(), "entry {i} 数据不越界");
            assert_eq!(u32_at(&ico, offset), 40, "DIB BITMAPINFOHEADER");
            assert_eq!(u32_at(&ico, offset + 4), size, "DIB width");
            assert_eq!(u32_at(&ico, offset + 8), size * 2, "DIB height=2*h");
            assert_eq!(u16_at(&ico, offset + 12), 1, "DIB planes");
            assert_eq!(u16_at(&ico, offset + 14), 32, "DIB bpp");
            expected_offset += bytes;
        }
        assert_eq!(expected_offset, ico.len(), "无多余尾字节");
    }

    /// 色标图案：角落透明、中心为环境色、外圈含白色描边；PNG 有标准签名
    #[test]
    fn badge_render_has_expected_pixels_and_png_signature() {
        let rgb = (0x62, 0xa3, 0xe0);
        let img = render_badge_rgba(64, rgb);
        assert_eq!(img.width(), 64);
        assert_eq!(img.get_pixel(0, 0)[3], 0, "角落透明");
        let center = img.get_pixel(32, 32);
        assert_eq!([center[0], center[1], center[2], center[3]], [rgb.0, rgb.1, rgb.2, 255]);
        // 半径 ~0.45*64≈28.8 处是白色描边
        let edge = img.get_pixel(32 + 29, 32);
        assert_eq!([edge[0], edge[1], edge[2], edge[3]], [255, 255, 255, 255]);

        let png = build_badge_png(32, rgb).unwrap();
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a], "PNG 签名");
        assert!(png.len() > 64);
    }
}
