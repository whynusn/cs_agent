//! Direct2D + DirectWrite painter for the overlay window.
//!
//! Design tokens are taken directly from Microsoft Fluent / WinUI 3
//! (`CornerRadius_themeresources.xaml`, `Common_themeresources.xaml`) and
//! Slint's Fluent style (`internal/compiler/widgets/fluent/styling.slint`,
//! `button.slint`, `lineedit.slint`).
//!
//! Rendering notes:
//! - Geometry is anti-aliased by Direct2D (`SetAntialiasMode`) instead of GDI
//!   `RoundRect` which has no anti-aliasing.
//! - Coordinates are logical 96-DPI DIPs; `SetDpi` maps them to physical
//!   device pixels at the active monitor DPI.
//! - Text uses DirectWrite with real `SemiBold` (600) weight, uniform line
//!   spacing and optical baseline placement, grayscale antialiasing and
//!   character-ellipsis trimming. Grayscale AA matches WinUI / Slint's
//!   glyph alpha-blending on dark surfaces without ClearType color fringing.

use std::collections::HashMap;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_SOLID,
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_FEATURE_LEVEL_DEFAULT, D2D1_LINE_JOIN_ROUND, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
    D2D1_STROKE_STYLE_PROPERTIES, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteInlineObject,
    IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_LINE_SPACING_METHOD_UNIFORM,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_TRIMMING_GRANULARITY_NONE,
    DWRITE_WORD_WRAPPING, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::HDC;
use windows_numerics::{Matrix3x2, Vector2};

/// 8-bit RGBA color token so palette values match design source hex exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rgba(pub u8, pub u8, pub u8, pub u8);

impl Rgba {
    pub(crate) const fn rgb(hex: u32) -> Self {
        Self(
            ((hex >> 16) & 0xff) as u8,
            ((hex >> 8) & 0xff) as u8,
            (hex & 0xff) as u8,
            255,
        )
    }

    pub(crate) const fn argb(a: u8, hex: u32) -> Self {
        Self(
            ((hex >> 16) & 0xff) as u8,
            ((hex >> 8) & 0xff) as u8,
            (hex & 0xff) as u8,
            a,
        )
    }

    fn color_f(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: self.0 as f32 / 255.0,
            g: self.1 as f32 / 255.0,
            b: self.2 as f32 / 255.0,
            a: self.3 as f32 / 255.0,
        }
    }

    fn key(self) -> u32 {
        ((self.3 as u32) << 24) | ((self.0 as u32) << 16) | ((self.1 as u32) << 8) | self.2 as u32
    }

    pub(crate) fn with_alpha_mul(self, factor: f32) -> Self {
        let a = ((self.3 as f32 * factor.clamp(0.0, 1.0)).round() as u8).min(self.3);
        Self(self.0, self.1, self.2, a)
    }
}

/// Linearly interpolate RGBA channels for smooth hover / entrance transitions.
pub(crate) fn mix_rgba(from: Rgba, to: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let ch = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    Rgba(
        ch(from.0, to.0),
        ch(from.1, to.1),
        ch(from.2, to.2),
        ch(from.3, to.3),
    )
}

/// Palette tokens: Slint Fluent Dark + WinUI 3 Dark theme colors.
pub(crate) mod palette {
    use super::Rgba;

    /// WinUI 3 `SolidBackgroundFillColorBase` Dark (`generic.xaml`).
    pub const BACKGROUND: Rgba = Rgba::rgb(0x202020);
    /// Slint Fluent `control-background` `#FFFFFF0F`.
    pub const CONTROL_FILL: Rgba = Rgba::argb(0x0f, 0xffffff);
    /// Slint Fluent `control-secondary` `#FFFFFF14` (hover / subtle selection).
    pub const CONTROL_HOVER: Rgba = Rgba::argb(0x14, 0xffffff);
    /// Slint Fluent `control-tertiary` `#FFFFFF08` (pressed).
    pub const CONTROL_PRESSED: Rgba = Rgba::argb(0x08, 0xffffff);
    /// Selected list item fill (slightly above hover).
    pub const ROW_SELECTED: Rgba = Rgba::argb(0x16, 0xffffff);
    /// Slint Fluent `border` / `divider` `#FFFFFF14`.
    pub const DIVIDER: Rgba = Rgba::argb(0x14, 0xffffff);
    pub const BORDER: Rgba = Rgba::argb(0x17, 0xffffff);
    pub const FIELD_BORDER: Rgba = Rgba::argb(0x20, 0xffffff);
    /// Solid fills matching the EDIT control background brushes 1:1.
    pub const FIELD_IDLE_SOLID: Rgba = Rgba::rgb(0x2d2d2d);
    pub const FIELD_FOCUS_SOLID: Rgba = Rgba::rgb(0x1f1f1f);

    pub const TEXT_PRIMARY: Rgba = Rgba::rgb(0xffffff);
    /// Slint Fluent `text-secondary` `#FFFFFFC9` (WinUI TextFillColorSecondary).
    pub const TEXT_SECONDARY: Rgba = Rgba::argb(0xc9, 0xffffff);
    /// Slint Fluent `text-tertiary` `#FFFFFF8A`.
    pub const TEXT_TERTIARY: Rgba = Rgba::argb(0x8a, 0xffffff);

    /// WinUI 11 / Slint Fluent accent `#60CDFF`.
    pub const ACCENT: Rgba = Rgba::rgb(0x60cdff);
    /// Slint `secondary-accent-background` = accent at 0.9 alpha.
    pub const ACCENT_HOVER: Rgba = Rgba::argb(0xe6, 0x60cdff);
    /// Slint `tertiary-accent-background` = accent at 0.8 alpha.
    pub const ACCENT_PRESSED: Rgba = Rgba::argb(0xcc, 0x60cdff);
    /// `accent-foreground` on `#60CDFF`.
    pub const TEXT_ON_ACCENT: Rgba = Rgba::rgb(0x000000);
    pub const ACCENT_SOFT_BG: Rgba = Rgba::argb(0x1f, 0x60cdff);

    /// WinUI `SystemFillColorSuccessIcon` Dark.
    pub const SUCCESS: Rgba = Rgba::rgb(0x6ccb5f);
    /// WinUI `SystemFillColorCautionIcon` Dark (`#FCE100`).
    pub const CAUTION: Rgba = Rgba::rgb(0xfce100);
    pub const CAUTION_GLYPH: Rgba = Rgba::rgb(0x202020);
    /// WinUI title-bar close button hover (`#C42B1C`).
    pub const CLOSE_HOVER: Rgba = Rgba::rgb(0xc42b1c);
}

pub(crate) struct D2dRenderer {
    factory: ID2D1Factory,
    write_factory: IDWriteFactory,
    target: Option<ID2D1DCRenderTarget>,
    icon_stroke: Option<ID2D1StrokeStyle>,
    dpi: f32,
    formats: HashMap<&'static str, IDWriteTextFormat>,
    brushes: HashMap<u32, ID2D1SolidColorBrush>,
}

impl D2dRenderer {
    pub(crate) fn new(dpi: f32) -> Self {
        let factory: ID2D1Factory = unsafe {
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                .expect("D2D1CreateFactory failed")
        };
        let icon_props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            dashCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            miterLimit: 10.0,
            dashStyle: D2D1_DASH_STYLE_SOLID,
            dashOffset: 0.0,
        };
        let icon_stroke = unsafe { factory.CreateStrokeStyle(&icon_props, None) }.ok();
        Self {
            factory,
            write_factory: unsafe {
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).expect("DWriteCreateFactory failed")
            },
            target: None,
            icon_stroke,
            dpi: dpi.max(96.0),
            formats: HashMap::new(),
            brushes: HashMap::new(),
        }
    }

    pub(crate) fn set_dpi(&mut self, dpi: f32) {
        self.dpi = dpi.max(96.0);
    }

    fn ensure_target(&mut self) -> windows::core::Result<()> {
        if self.target.is_none() {
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: self.dpi,
                dpiY: self.dpi,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let target = unsafe { self.factory.CreateDCRenderTarget(&props) }?;
            unsafe {
                target.SetDpi(self.dpi, self.dpi);
            }
            self.target = Some(target);
        }
        Ok(())
    }

    pub(crate) fn render_frame(
        &mut self,
        hdc: HDC,
        width: i32,
        height: i32,
        draw: impl FnOnce(&mut Self),
    ) {
        if self.ensure_target().is_err() {
            return;
        }
        let Some(target) = self.target.clone() else {
            return;
        };
        let rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        if unsafe { target.BindDC(hdc, &rect) }.is_err() {
            return;
        }
        unsafe {
            target.SetDpi(self.dpi, self.dpi);
        }
        unsafe {
            target.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            target.BeginDraw();
            target.SetTransform(&Matrix3x2::identity());
            target.Clear(Some(&palette::BACKGROUND.color_f()));
        }
        draw(self);
        unsafe {
            if target.EndDraw(None, None).is_err() {
                self.target = None;
                self.brushes.clear();
            }
        }
    }

    fn brush(&mut self, color: Rgba) -> ID2D1SolidColorBrush {
        if self.brushes.len() > 512 {
            self.brushes.clear();
        }
        let key = color.key();
        if let Some(brush) = self.brushes.get(&key) {
            return brush.clone();
        }
        let target = self.target.as_ref().expect("target must exist in frame");
        let brush = unsafe { target.CreateSolidColorBrush(&color.color_f(), None) }
            .expect("CreateSolidColorBrush failed");
        self.brushes.insert(key, brush.clone());
        brush
    }

    pub(crate) fn fill_rect(&mut self, l: f32, t: f32, w: f32, h: f32, color: Rgba) {
        let rect = D2D_RECT_F {
            left: l,
            top: t,
            right: l + w,
            bottom: t + h,
        };
        let brush = self.brush(color);
        if let Some(target) = self.target.as_ref() {
            unsafe {
                target.FillRectangle(&rect, &brush);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rrect(
        &mut self,
        l: f32,
        t: f32,
        w: f32,
        h: f32,
        radius: f32,
        fill: Option<Rgba>,
        stroke: Option<(Rgba, f32)>,
    ) {
        let rounded = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: l,
                top: t,
                right: l + w,
                bottom: t + h,
            },
            radiusX: radius,
            radiusY: radius,
        };
        if let Some(fill_color) = fill {
            let brush = self.brush(fill_color);
            if let Some(target) = self.target.as_ref() {
                unsafe {
                    target.FillRoundedRectangle(&rounded, &brush);
                }
            }
        }
        if let Some((stroke_color, width)) = stroke {
            let brush = self.brush(stroke_color);
            if let Some(target) = self.target.as_ref() {
                unsafe {
                    target.DrawRoundedRectangle(&rounded, &brush, width, None::<&ID2D1StrokeStyle>);
                }
            }
        }
    }

    pub(crate) fn circle(&mut self, cx: f32, cy: f32, radius: f32, fill: Rgba) {
        let ellipse = D2D1_ELLIPSE {
            point: Vector2 { X: cx, Y: cy },
            radiusX: radius,
            radiusY: radius,
        };
        let brush = self.brush(fill);
        if let Some(target) = self.target.as_ref() {
            unsafe {
                target.FillEllipse(&ellipse, &brush);
            }
        }
    }

    /// Round-capped line for vector icons (close, chevrons, status glyph).
    pub(crate) fn icon_line(
        &mut self,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        width: f32,
        color: Rgba,
    ) {
        let brush = self.brush(color);
        let stroke = self.icon_stroke.as_ref();
        if let Some(target) = self.target.as_ref() {
            unsafe {
                target.DrawLine(
                    Vector2 { X: x1, Y: y1 },
                    Vector2 { X: x2, Y: y2 },
                    &brush,
                    width,
                    stroke,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn text(
        &mut self,
        key: &'static str,
        value: &str,
        l: f32,
        t: f32,
        w: f32,
        h: f32,
        color: Rgba,
    ) {
        if value.is_empty() {
            return;
        }
        self.ensure_format(key);
        let Some(format) = self.formats.get(key).cloned() else {
            return;
        };
        let rect = D2D_RECT_F {
            left: l,
            top: t,
            right: l + w,
            bottom: t + h,
        };
        let brush = self.brush(color);
        let wide: Vec<u16> = value.encode_utf16().collect();
        if let Some(target) = self.target.as_ref() {
            unsafe {
                target.DrawText(
                    &wide,
                    &format,
                    &rect,
                    &brush,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                    DWRITE_MEASURING_MODE_NATURAL,
                );
            }
        }
    }

    fn ensure_format(&mut self, key: &'static str) {
        if self.formats.contains_key(key) {
            return;
        }
        if let Some(format) = self.make_format(key) {
            self.formats.insert(key, format);
        }
    }

    fn make_format(&self, key: &'static str) -> Option<IDWriteTextFormat> {
        // (family, size DIP, weight, text align, para align, line height, wrap, ellipsis)
        #[allow(clippy::type_complexity)]
        let spec: (
            PCWSTR,
            f32,
            DWRITE_FONT_WEIGHT,
            DWRITE_TEXT_ALIGNMENT,
            DWRITE_PARAGRAPH_ALIGNMENT,
            f32,
            DWRITE_WORD_WRAPPING,
            bool,
        ) = match key {
            // WinUI typography: ControlContentThemeFontSize = 14, SemiBold title.
            "title" => (
                w!("Microsoft YaHei UI"),
                14.0,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                20.0,
                DWRITE_WORD_WRAPPING_NO_WRAP,
                true,
            ),
            "status" => (
                w!("Microsoft YaHei UI"),
                12.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                16.0,
                DWRITE_WORD_WRAPPING_NO_WRAP,
                true,
            ),
            // Buyer message: Body 14px / 20px line height, wraps to two lines.
            "body" => (
                w!("Microsoft YaHei UI"),
                14.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                20.0,
                DWRITE_WORD_WRAPPING_WRAP,
                true,
            ),
            "row_message" => (
                w!("Microsoft YaHei UI"),
                13.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                16.0,
                DWRITE_WORD_WRAPPING_NO_WRAP,
                true,
            ),
            "row_draft" | "caption" => (
                w!("Microsoft YaHei UI"),
                12.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                16.0,
                DWRITE_WORD_WRAPPING_NO_WRAP,
                true,
            ),
            // Slint Button text: horizontal center + vertical center, 14px Normal.
            "button" => (
                w!("Microsoft YaHei UI"),
                14.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                20.0,
                DWRITE_WORD_WRAPPING_NO_WRAP,
                false,
            ),
            "numeric" => (
                w!("Segoe UI"),
                12.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                16.0,
                DWRITE_WORD_WRAPPING_NO_WRAP,
                false,
            ),
            "avatar" => (
                w!("Microsoft YaHei UI"),
                10.5,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                14.0,
                DWRITE_WORD_WRAPPING_NO_WRAP,
                false,
            ),
            _ => return None,
        };
        let (family, size, weight, align, para_align, line_height, wrap, ellipsis) = spec;
        let format = unsafe {
            self.write_factory.CreateTextFormat(
                family,
                None::<&IDWriteFontCollection>,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                PCWSTR::null(),
            )
        }
        .ok()?;
        unsafe {
            let _ = format.SetTextAlignment(align);
            let _ = format.SetParagraphAlignment(para_align);
            let _ = format.SetWordWrapping(wrap);
            // Optical baseline: center of uniform line box + optical glyph half-height.
            let baseline = line_height / 2.0 + size * 0.36;
            let _ =
                format.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line_height, baseline);
            let granularity = if ellipsis {
                DWRITE_TRIMMING_GRANULARITY_CHARACTER
            } else {
                DWRITE_TRIMMING_GRANULARITY_NONE
            };
            let trimming = DWRITE_TRIMMING {
                granularity,
                delimiter: 0,
                delimiterCount: 0,
            };
            if ellipsis {
                if let Ok(sign) = self.write_factory.CreateEllipsisTrimmingSign(&format) {
                    let _ = format.SetTrimming(&trimming, Some(&sign));
                } else {
                    let _ = format.SetTrimming(&trimming, None::<&IDWriteInlineObject>);
                }
            } else {
                let _ = format.SetTrimming(&trimming, None::<&IDWriteInlineObject>);
            }
        }
        Some(format)
    }
}
