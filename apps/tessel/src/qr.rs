//! 二维码：把一条记录带到手机上。手机扫一扫就拿到内容本身，不联网、手机上不用装 App。

use std::sync::Arc;

use gpui_kit::{Image, ImageFormat};
use qrcodegen::{QrCode, QrCodeEcc, QrSegment, Version};

/// 最大版本（117×117 个模块）：再密手机对着屏幕就不好扫了。
/// 大约能放 1200 个英文字符、400 个汉字
const MAX_VERSION: u8 = 25;
/// 四周留白的模块数（标准要求至少 4 个）
const QUIET: i32 = 4;

pub struct QrImage {
    pub image: Arc<Image>,
    /// 显示的边长（逻辑像素）
    pub size: f32,
}

/// 生成二维码图片：每个模块占整数个物理像素，显示时不会发糊。
/// `target` 是期望的边长（逻辑像素），`scale` 是窗口的缩放比例。内容太长时返回 `None`
pub fn render(text: &str, target: f32, scale: f32) -> Option<QrImage> {
    let segments = QrSegment::make_segments(text);
    // 从最低纠错级别开始，放得下时自动提高（boost）
    let qr = QrCode::encode_segments_advanced(
        &segments,
        QrCodeEcc::Low,
        Version::MIN,
        Version::new(MAX_VERSION),
        None,
        true,
    )
    .ok()?;
    let modules = qr.size() + QUIET * 2;
    let module_px = ((target * scale) / modules as f32).floor().max(2.0) as u32;
    let side = modules as u32 * module_px;
    let bitmap = image::GrayImage::from_fn(side, side, |x, y| {
        let mx = (x / module_px) as i32 - QUIET;
        let my = (y / module_px) as i32 - QUIET;
        // 超出范围的坐标 get_module 返回 false（白色），正好是留白
        image::Luma([if qr.get_module(mx, my) { 0 } else { 255 }])
    });
    let mut png = Vec::new();
    bitmap
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(QrImage {
        image: Arc::new(Image::from_bytes(ImageFormat::Png, png)),
        size: side as f32 / scale,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_limits() {
        let qr = render("https://github.com/FarL1/tessel", 300.0, 1.5).unwrap();
        assert!(qr.size <= 300.0 && qr.size > 200.0, "{}", qr.size);
        assert!(render(&"中".repeat(300), 300.0, 1.0).is_some());
        assert!(render(&"中".repeat(2000), 300.0, 1.0).is_none());
    }
}
