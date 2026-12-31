//! Per-pixel-alpha layered window backed by a Direct2D software render target
//! and smooth single-column height transitions (anchoring either top or bottom).

use super::color::Color;
use super::gfx::Gfx;
use super::layout::{Ctx, El, Rect, layout_root};
use super::paint::{DrawState, Painter};
use std::time::Instant;
use windows::Win32::Foundation::{HWND, POINT, RECT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{D2D1_ANTIALIAS_MODE_ALIASED, ID2D1DCRenderTarget};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR};

const TRANSITION_MS: f32 = 200.0;

fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

#[derive(Clone, Copy, Debug)]
pub enum EdgeSlide {
    /// Slides vertically out of / into `edge_px` (monitor work-area top) without ever crossing above `edge_px`.
    Top { reveal: f32, inset_dip: f32, edge_px: i32 },
    /// Slides horizontally out of / into `edge_px` (monitor work-area right) without ever crossing right of `edge_px`.
    Right { reveal: f32, inset_dip: f32, edge_px: i32 },
}

#[derive(Clone, Copy)]
struct HeightTransition {
    from_h: f32,
    from_y: f32,
    started: Instant,
    current_h: f32,
    current_y: f32,
    anchor_bottom: bool,
}

pub struct Surface {
    pub hwnd: HWND,
    mem_dc: HDC,
    dib: HBITMAP,
    old: HGDIOBJ,
    px: (i32, i32),
    buffer_size: (i32, i32),
    target: ID2D1DCRenderTarget,
    pub painter: Painter,
    pub animate: bool,
    pub scale: f32,
    pub root: Option<El>,
    /// Target content size in DIPs from the last layout.
    pub size: (f32, f32),
    /// Target window position in physical pixels.
    pub pos: (i32, i32),
    pub alpha: u8,
    pub visible: bool,
    pub edge_slide: Option<EdgeSlide>,
    transition: Option<HeightTransition>,
    visual_pos: (i32, i32),
}

impl Surface {
    pub fn create(
        gfx: &Gfx,
        class: PCWSTR,
        title: &str,
        ex_style: WINDOW_EX_STYLE,
        owner: Option<HWND>,
    ) -> Option<Surface> {
        unsafe {
            let hwnd = CreateWindowExW(
                ex_style | WS_EX_LAYERED,
                class,
                &windows::core::HSTRING::from(title),
                WS_POPUP,
                0,
                0,
                1,
                1,
                owner,
                None,
                None,
                None,
            )
            .ok()?;
            let screen = GetDC(None);
            let mem_dc = CreateCompatibleDC(Some(screen));
            ReleaseDC(None, screen);
            let target = gfx.create_dc_target().ok()?;
            let painter = Painter::new(target.cast().ok()?);
            let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
            if super::window_layer::install(hwnd, ex_style.contains(WS_EX_TOPMOST)).is_err() {
                let _ = DeleteDC(mem_dc);
                let _ = DestroyWindow(hwnd);
                return None;
            }
            Some(Surface {
                hwnd,
                mem_dc,
                dib: HBITMAP::default(),
                old: HGDIOBJ::default(),
                px: (0, 0),
                buffer_size: (0, 0),
                target,
                painter,
                animate: true,
                scale,
                root: None,
                size: (0.0, 0.0),
                pos: (0, 0),
                alpha: 255,
                visible: false,
                edge_slide: None,
                transition: None,
                visual_pos: (0, 0),
            })
        }
    }

    pub fn refresh_dpi(&mut self) -> bool {
        let scale = unsafe { GetDpiForWindow(self.hwnd).max(96) as f32 / 96.0 };
        let changed = (scale - self.scale).abs() > 0.001;
        self.scale = scale;
        changed
    }

    /// Measures and arranges `root`, optionally initiating a smooth height transition
    /// from the currently displayed height without shifting the anchored edge.
    pub fn set_root(
        &mut self,
        gfx: &Gfx,
        mut root: El,
        max: (f32, f32),
        animated: bool,
        anchor_bottom: bool,
    ) {
        self.animate = animated;
        let prev_h = self.transition.map_or(self.size.1, |t| t.current_h);
        let prev_y = self.transition.map_or(self.pos.1 as f32, |t| t.current_y);
        let ctx = Ctx { gfx, scale: self.scale };
        let next_size = layout_root(&mut root, max, &ctx);
        self.size = next_size;
        self.root = Some(root);

        if animated && self.visible && prev_h > 1.0 && (next_size.1 - prev_h).abs() > 2.0 {
            self.transition = Some(HeightTransition {
                from_h: prev_h,
                from_y: prev_y,
                started: Instant::now(),
                current_h: prev_h,
                current_y: prev_y,
                anchor_bottom,
            });
        } else if !animated {
            self.transition = None;
        }
    }

    pub fn cancel_transition(&mut self) {
        self.transition = None;
    }

    pub fn transitioning(&self) -> bool {
        self.transition.is_some() || self.painter.motion.moving()
    }

    pub fn px_size(&self) -> (i32, i32) {
        (
            (self.size.0 * self.scale).ceil().max(1.0) as i32,
            (self.size.1 * self.scale).ceil().max(1.0) as i32,
        )
    }

    pub fn hit(&self, x: f32, y: f32) -> Option<(u32, Option<String>, bool, Rect)> {
        let root = self.root.as_ref()?;
        let (x_adj, y_adj) = if let Some(slide) = self.edge_slide {
            match slide {
                EdgeSlide::Top { reveal, inset_dip, .. } => {
                    let r = reveal.clamp(0.0, 1.0);
                    let shell_h = (self.size.1 - 2.0 * inset_dip).max(1.0);
                    let visible_shell_h = (shell_h * r).max(2.0 / self.scale);
                    let shift_y = visible_shell_h - (self.size.1 - inset_dip);
                    (x, y - shift_y)
                }
                EdgeSlide::Right { reveal, inset_dip, .. } => {
                    let r = reveal.clamp(0.0, 1.0);
                    let shift_x = inset_dip * r - inset_dip;
                    (x - shift_x, y)
                }
            }
        } else if let Some(t) = self.transition {
            if t.anchor_bottom {
                (x, y + (self.size.1 - t.current_h))
            } else {
                (x, y)
            }
        } else {
            (x, y)
        };
        super::layout::hit(root, x_adj, y_adj)
    }

    fn ensure_buffer(&mut self, w: i32, h: i32) -> bool {
        let capacity = if self.edge_slide.is_some() {
            let full_w = (self.size.0 * self.scale).ceil().max(w as f32) as i32;
            let full_h = (self.size.1 * self.scale).ceil().max(h as f32) as i32;
            (full_w, full_h)
        } else if let Some(t) = self.transition {
            let max_h = (self.size.1.max(t.from_h) * self.scale).ceil().max(h as f32) as i32;
            (w, max_h)
        } else {
            (w, h)
        };
        let reuse_larger = self.transition.is_some() || self.edge_slide.is_some();
        if !self.dib.is_invalid()
            && (self.buffer_size == capacity
                || (reuse_larger && self.buffer_size.0 >= capacity.0 && self.buffer_size.1 >= capacity.1))
        {
            self.px = (w, h);
            return true;
        }
        unsafe {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: capacity.0,
                    biHeight: -capacity.1,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(dib) = CreateDIBSection(Some(self.mem_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                return false;
            };
            let previous = SelectObject(self.mem_dc, dib.into());
            if self.dib.is_invalid() {
                self.old = previous;
            } else {
                let _ = DeleteObject(self.dib.into());
            }
            self.dib = dib;
            self.buffer_size = capacity;
            self.px = (w, h);
        }
        true
    }

    pub fn render(&mut self, gfx: &Gfx, state: &DrawState) {
        let now = Instant::now();
        self.painter.motion.begin(now, self.animate);
        let Some(root) = self.root.take() else { return };

        let mut draw_w_dip = self.size.0;
        let mut draw_h_dip = self.size.1;
        let mut left_px = self.pos.0;
        let mut top_px = self.pos.1;
        let mut shift_x_dip = 0.0f32;
        let mut shift_y_dip = 0.0f32;
        let mut clip_bounds = false;
        let (w, h);

        if let Some(slide) = self.edge_slide {
            self.transition = None;
            match slide {
                EdgeSlide::Top { reveal, inset_dip, edge_px } => {
                    let r = reveal.clamp(0.0, 1.0);
                    let shell_h = (self.size.1 - 2.0 * inset_dip).max(1.0);
                    let visible_shell_h = (shell_h * r).max(2.0 / self.scale);
                    draw_h_dip = visible_shell_h + inset_dip * r;
                    shift_y_dip = visible_shell_h - (self.size.1 - inset_dip);
                    top_px = edge_px;
                    w = (draw_w_dip * self.scale).ceil().max(1.0) as i32;
                    h = (draw_h_dip * self.scale).ceil().max(1.0) as i32;
                }
                EdgeSlide::Right { reveal, inset_dip, edge_px } => {
                    let r = reveal.clamp(0.0, 1.0);
                    let shell_w = (self.size.0 - 2.0 * inset_dip).max(1.0);
                    let visible_shell_w = (shell_w * r).max(2.0 / self.scale);
                    let left_shadow = inset_dip * r;
                    draw_w_dip = left_shadow + visible_shell_w;
                    shift_x_dip = left_shadow - inset_dip;
                    w = (draw_w_dip * self.scale).ceil().max(1.0) as i32;
                    h = (draw_h_dip * self.scale).ceil().max(1.0) as i32;
                    left_px = edge_px - w;
                }
            }
            clip_bounds = true;
        } else {
            if let Some(mut tr) = self.transition {
                let elapsed_ms = now.saturating_duration_since(tr.started).as_secs_f32() * 1000.0;
                let raw_t = (elapsed_ms / TRANSITION_MS).clamp(0.0, 1.0);
                let k = ease_out_cubic(raw_t);
                draw_h_dip = (tr.from_h + (self.size.1 - tr.from_h) * k).max(1.0);
                let y_f = tr.from_y + (self.pos.1 as f32 - tr.from_y) * k;
                top_px = y_f.round() as i32;
                tr.current_h = draw_h_dip;
                tr.current_y = y_f;
                if tr.anchor_bottom {
                    shift_y_dip = draw_h_dip - self.size.1;
                }
                clip_bounds = true;
                if raw_t >= 1.0 {
                    self.transition = None;
                    draw_h_dip = self.size.1;
                    top_px = self.pos.1;
                    shift_y_dip = 0.0;
                    clip_bounds = false;
                } else {
                    self.transition = Some(tr);
                }
            }
            w = (draw_w_dip * self.scale).ceil().max(1.0) as i32;
            h = (draw_h_dip * self.scale).ceil().max(1.0) as i32;
        }

        self.visual_pos = (left_px, top_px);

        if !self.ensure_buffer(w, h) {
            self.root = Some(root);
            return;
        }

        unsafe {
            let rect = RECT { left: 0, top: 0, right: w, bottom: h };
            if self.target.BindDC(self.mem_dc, &rect).is_ok() {
                self.target.SetDpi(96.0 * self.scale, 96.0 * self.scale);
                self.target.BeginDraw();
                self.target.Clear(Some(&Color::argb(0, 0, 0, 0).d2d(1.0)));

                if clip_bounds {
                    let clip = D2D_RECT_F { left: 0.0, top: 0.0, right: draw_w_dip, bottom: draw_h_dip };
                    self.target.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
                }
                if shift_x_dip.abs() > 0.01 || shift_y_dip.abs() > 0.01 {
                    let identity = windows_numerics::Matrix3x2::identity();
                    self.target.SetTransform(&windows_numerics::Matrix3x2 {
                        M31: shift_x_dip,
                        M32: shift_y_dip,
                        ..identity
                    });
                    self.painter.draw(&root, gfx, state);
                    self.target.SetTransform(&identity);
                } else {
                    self.painter.draw(&root, gfx, state);
                }
                if clip_bounds {
                    self.target.PopAxisAlignedClip();
                }

                if let Err(error) = self.target.EndDraw(None, None) {
                    crate::util::log::write(format!("EndDraw failed: {error}"));
                    self.painter.reset_caches();
                }
            }
        }

        self.root = Some(root);
        self.present();
    }

    pub fn present(&mut self) {
        let (w, h) = self.px;
        let (x, y) = if self.transition.is_some() || self.edge_slide.is_some() { self.visual_pos } else { self.pos };
        unsafe {
            let screen = GetDC(None);
            let pos = POINT { x, y };
            let size = SIZE { cx: w, cy: h };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: self.alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            if let Err(error) = UpdateLayeredWindow(
                self.hwnd,
                Some(screen),
                Some(&pos),
                Some(&size),
                Some(self.mem_dc),
                Some(&src),
                Default::default(),
                Some(&blend),
                ULW_ALPHA,
            ) {
                crate::util::log::write(format!("UpdateLayeredWindow failed: {error} size={w}x{h}"));
            }
            ReleaseDC(None, screen);
        }
    }

    pub fn show(&mut self, activate: bool) {
        if !self.visible {
            self.visible = super::window_layer::show(self.hwnd, activate);
        }
    }

    pub fn hide(&mut self) {
        self.painter.motion.clear();
        self.edge_slide = None;
        self.transition = None;
        if self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }

    pub fn set_topmost(&self, topmost: bool) {
        super::window_layer::set(self.hwnd, topmost);
    }

    pub fn to_dip(&self, x: i32, y: i32) -> (f32, f32) {
        (x as f32 / self.scale, y as f32 / self.scale)
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            if !self.dib.is_invalid() {
                SelectObject(self.mem_dc, self.old);
                let _ = DeleteObject(self.dib.into());
            }
            let _ = DeleteDC(self.mem_dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
