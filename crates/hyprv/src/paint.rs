//! GDI drawing for the native windows GPUI doesn't render: menus and the dragged tab.
//! Sizes and positions are physical pixels.

use std::ffi::c_void;

use gpui_kit::{DevicePixels, Hsla, Rgba, SvgRenderer, SvgSize, size};
use windows::{
    Win32::{
        Foundation::{COLORREF, RECT, SIZE},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, AlphaBlend, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
            BLENDFUNCTION, CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontIndirectW,
            CreateSolidBrush, DIB_RGB_COLORS, DRAW_TEXT_FORMAT, DeleteDC, DeleteObject, DrawTextW,
            FillRect, GetTextExtentPoint32W, HBITMAP, HDC, HFONT, LOGFONTW, SelectObject,
            SetBkMode, SetTextColor, TRANSPARENT,
        },
        UI::{
            HiDpi::SystemParametersInfoForDpi,
            WindowsAndMessaging::{
                CreateIconIndirect, ICONINFO, NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS,
            },
        },
    },
    core::w,
};

use crate::win;

pub fn scaled(logical: i32, dpi: u32) -> i32 {
    (logical * dpi as i32 + 48) / 96
}

/// `color` as it looks on top of an opaque color.
pub fn on(color: Hsla, below: Hsla) -> COLORREF {
    let c = Rgba::from(below.blend(color));
    let byte = |v: f32| (v.clamp(0., 1.) * 255.).round() as u32;
    COLORREF(byte(c.r) | byte(c.g) << 8 | byte(c.b) << 16)
}

pub struct Font(HFONT);

impl Font {
    /// The font Windows uses for menus.
    pub fn menu(dpi: u32) -> Self {
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        unsafe {
            _ = SystemParametersInfoForDpi(
                SPI_GETNONCLIENTMETRICS.0,
                metrics.cbSize,
                Some((&raw mut metrics).cast()),
                0,
                dpi,
            );
            Self(CreateFontIndirectW(&metrics.lfMenuFont))
        }
    }

    /// The font of the [`crate::ui::icons`] glyphs.
    pub fn glyphs(logical_size: i32, dpi: u32) -> Self {
        let mut font = LOGFONTW {
            lfHeight: -scaled(logical_size, dpi),
            ..Default::default()
        };
        let name = w!("Segoe MDL2 Assets");
        let name = unsafe { name.as_wide() };
        font.lfFaceName[..name.len()].copy_from_slice(name);
        Self(unsafe { CreateFontIndirectW(&font) })
    }

    pub fn width(&self, text: &[u16]) -> i32 {
        let mut size = SIZE::default();
        unsafe {
            let dc = CreateCompatibleDC(None);
            let old = SelectObject(dc, self.0.into());
            _ = GetTextExtentPoint32W(dc, text, &mut size);
            SelectObject(dc, old);
            _ = DeleteDC(dc);
        }
        size.cx
    }

    pub fn draw(&self, dc: HDC, text: &[u16], at: RECT, color: COLORREF, format: DRAW_TEXT_FORMAT) {
        let (mut text, mut at) = (text.to_vec(), at);
        unsafe {
            let old = SelectObject(dc, self.0.into());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, color);
            DrawTextW(dc, &mut text, &mut at, format);
            SelectObject(dc, old);
        }
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        unsafe { _ = DeleteObject(self.0.into()) };
    }
}

pub fn fill(dc: HDC, area: RECT, color: COLORREF) {
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(dc, &area, brush);
        _ = DeleteObject(brush.into());
    }
}

/// A shape to draw in any color.
pub struct Mask {
    width: i32,
    height: i32,
    alpha: Vec<u8>,
}

impl Mask {
    pub fn from_svg(renderer: &SvgRenderer, svg: &[u8], width: i32, height: i32) -> Option<Self> {
        let size = SvgSize::ExactSize(size(DevicePixels(width), DevicePixels(height)));
        let image = renderer
            .render_parsed(&renderer.parse_svg(svg).ok()?, size)
            .ok()?;
        let actual = image.size(0);
        Some(Self {
            width: actual.width.0,
            height: actual.height.0,
            alpha: image
                .as_bytes(0)?
                .iter()
                .skip(3)
                .step_by(4)
                .copied()
                .collect(),
        })
    }

    pub fn round_rect(renderer: &SvgRenderer, w: i32, h: i32, radius: i32) -> Option<Self> {
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}"><rect width="{w}" height="{h}" rx="{radius}"/></svg>"#
        );
        Self::from_svg(renderer, svg.as_bytes(), w, h)
    }

    pub fn draw(&self, dc: HDC, x: i32, y: i32, color: COLORREF) {
        let (w, h) = (self.width, self.height);
        // AlphaBlend wants the color multiplied by the alpha.
        let Some(bitmap) = self.bitmap(color, true) else {
            return;
        };
        unsafe {
            let source = CreateCompatibleDC(Some(dc));
            let old = SelectObject(source, bitmap.into());
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
                ..Default::default()
            };
            _ = AlphaBlend(dc, x, y, w, h, source, 0, 0, w, h, blend);
            SelectObject(source, old);
            _ = DeleteDC(source);
            _ = DeleteObject(bitmap.into());
        }
    }

    pub fn icon(&self, color: COLORREF) -> Option<win::Icon> {
        let bitmap = self.bitmap(color, false)?;
        unsafe {
            // Required, but the alpha channel decides.
            let mask = CreateBitmap(self.width, self.height, 1, 1, None);
            let info = ICONINFO {
                fIcon: true.into(),
                hbmMask: mask,
                hbmColor: bitmap,
                ..Default::default()
            };
            let icon = CreateIconIndirect(&info).ok();
            _ = DeleteObject(mask.into());
            _ = DeleteObject(bitmap.into());
            icon.map(win::Icon::new)
        }
    }

    fn bitmap(&self, color: COLORREF, premultiplied: bool) -> Option<HBITMAP> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: self.width,
                // Top row first.
                biHeight: -self.height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let [r, g, b, _] = color.0.to_le_bytes();
        let mut bits: *mut c_void = std::ptr::null_mut();
        let (bitmap, pixels) = unsafe {
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
            let pixels = std::slice::from_raw_parts_mut(bits.cast::<[u8; 4]>(), self.alpha.len());
            (bitmap, pixels)
        };
        for (pixel, &alpha) in pixels.iter_mut().zip(&self.alpha) {
            let scale = if premultiplied { u32::from(alpha) } else { 255 };
            let channel = |c: u8| (u32::from(c) * scale / 255) as u8;
            *pixel = [channel(b), channel(g), channel(r), alpha];
        }
        Some(bitmap)
    }
}
