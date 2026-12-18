// SPDX-License-Identifier: BSD-3-Clause
//! A text console on the firmware frame buffer, drawn with `jos-gfx` (the
//! font of the boot card), so the hypervisor's screen looks like the
//! rest of JuanitOS. The buffer is the one the Graphics Output Protocol
//! reported; it stays mapped after boot services end.
//!
//! A shadow copy in RAM is the source for scrolling: reading a frame
//! buffer back is slow (uncached), writing it is fast (write-combined).

use alloc::string::String;
use alloc::vec::Vec;

use jos_gfx::color::{Rgba, THEME};
use jos_gfx::font::{self, Font};
use jos_gfx::Image;

/// Bit positions of the three channels in a 32-bit pixel.
#[derive(Debug, Clone, Copy)]
pub struct PixelLayout {
    pub r_shift: u32,
    pub g_shift: u32,
    pub b_shift: u32,
}

impl PixelLayout {
    pub const RGB: PixelLayout = PixelLayout {
        r_shift: 0,
        g_shift: 8,
        b_shift: 16,
    };
    pub const BGR: PixelLayout = PixelLayout {
        r_shift: 16,
        g_shift: 8,
        b_shift: 0,
    };

    /// From channel masks (the "bitmask" pixel format), 8 bits each.
    pub fn from_masks(r: u32, g: u32, b: u32) -> Self {
        PixelLayout {
            r_shift: r.trailing_zeros().min(24),
            g_shift: g.trailing_zeros().min(24),
            b_shift: b.trailing_zeros().min(24),
        }
    }

    fn pack(&self, c: Rgba) -> u32 {
        (u32::from(c.r) << self.r_shift)
            | (u32::from(c.g) << self.g_shift)
            | (u32::from(c.b) << self.b_shift)
    }
}

const BANNER_HEIGHT: u32 = 72;
const MARGIN: u32 = 24;

pub struct FbConsole {
    base: *mut u32,
    width: u32,
    height: u32,
    /// Pixels per scan line.
    stride: u32,
    layout: PixelLayout,
    shadow: Vec<u32>,
    font: Font,
    scale: i32,
    line_height: u32,
    /// Top of the text area.
    top: u32,
    /// The row (pixel y) of the line being written.
    y: u32,
    line: String,
    background: u32,
}

impl FbConsole {
    /// # Safety
    /// `base` must point at `stride * height` 32-bit pixels of a mapped
    /// frame buffer that nothing else draws on from now on.
    pub unsafe fn new(
        base: *mut u32,
        width: u32,
        height: u32,
        stride: u32,
        layout: PixelLayout,
    ) -> Self {
        let scale = i32::try_from(height / 400).unwrap_or(2).clamp(2, 4);
        let line_height = u32::try_from(font::text_height(scale)).unwrap_or(14) + 10;
        let background = layout.pack(THEME.background);
        let c = FbConsole {
            base,
            width,
            height,
            stride,
            layout,
            shadow: alloc::vec![background; stride as usize * height as usize],
            font: Font::builtin(),
            scale,
            line_height,
            top: BANNER_HEIGHT + MARGIN,
            y: BANNER_HEIGHT + MARGIN,
            line: String::new(),
            background,
        };
        c.flush_rows(0, height);
        c
    }

    /// The title band at the top.
    pub fn banner(&mut self, title: &str, subtitle: &str) {
        let mut img = Image::new(self.width, BANNER_HEIGHT, THEME.background);
        let title_scale = 3;
        let m = i32::try_from(MARGIN).unwrap_or(24);
        self.font
            .draw_text(&mut img, m, 16, title, title_scale, THEME.accent);
        let title_w = self.font.text_width(title, title_scale);
        self.font.draw_text(
            &mut img,
            m + title_w + 24,
            16 + 7,
            subtitle,
            2,
            THEME.text_muted,
        );
        // A thin rule under the band.
        let rule = Image::new(self.width, 1, THEME.dim);
        self.blit(&img, 0, 0);
        self.blit(&rule, 0, BANNER_HEIGHT - 4);
    }

    /// Append text; lines are rendered as they complete, and the partial
    /// last line after every call so progress is visible.
    pub fn write_str(&mut self, s: &str) {
        for ch in s.chars() {
            if ch == '\n' {
                self.render_line();
                self.newline();
                continue;
            }
            if ch.is_control() {
                continue;
            }
            self.line.push(ch);
            if self.font.text_width(&self.line, self.scale) > self.text_width() {
                self.line.pop();
                self.render_line();
                self.newline();
                self.line.push(ch);
            }
        }
        if !self.line.is_empty() {
            self.render_line();
        }
    }

    fn text_width(&self) -> i32 {
        i32::try_from(self.width.saturating_sub(2 * MARGIN)).unwrap_or(0)
    }

    fn newline(&mut self) {
        self.line.clear();
        self.y += self.line_height;
        if self.y + self.line_height > self.height {
            self.scroll();
        }
    }

    /// Move the text area up by one line.
    fn scroll(&mut self) {
        let stride = self.stride as usize;
        let from = (self.top + self.line_height) as usize * stride;
        let to = self.top as usize * stride;
        let end = self.height as usize * stride;
        self.shadow.copy_within(from..end, to);
        let blank_from = end - self.line_height as usize * stride;
        if let Some(tail) = self.shadow.get_mut(blank_from..end) {
            tail.fill(self.background);
        }
        self.y -= self.line_height;
        self.flush_rows(self.top, self.height);
    }

    fn render_line(&mut self) {
        let w = u32::try_from(self.text_width()).unwrap_or(0);
        if w == 0 {
            return;
        }
        let mut img = Image::new(w, self.line_height, THEME.background);
        let line = core::mem::take(&mut self.line);
        self.font
            .draw_text(&mut img, 0, 4, &line, self.scale, THEME.text);
        self.line = line;
        self.blit(&img, MARGIN, self.y);
    }

    /// Copy an image into the shadow buffer and the frame buffer.
    fn blit(&mut self, img: &Image, x: u32, y: u32) {
        let stride = self.stride as usize;
        for row in 0..img.height() {
            let fy = y + row;
            if fy >= self.height {
                break;
            }
            let Some(src) = img.row(row) else { break };
            let start = fy as usize * stride + x as usize;
            let n = src.len().min(self.width.saturating_sub(x) as usize);
            let Some(dst) = self.shadow.get_mut(start..start + n) else {
                break;
            };
            for (d, s) in dst.iter_mut().zip(src) {
                *d = self.layout.pack(*s);
            }
        }
        self.flush_rows(y, (y + img.height()).min(self.height));
    }

    /// Write rows `from..to` of the shadow buffer to the frame buffer.
    fn flush_rows(&self, from: u32, to: u32) {
        let stride = self.stride as usize;
        let start = from as usize * stride;
        let end = to as usize * stride;
        let Some(rows) = self.shadow.get(start..end) else {
            return;
        };
        // SAFETY: `base` covers `stride * height` pixels (the constructor's
        // contract) and `start..end` lies within them.
        unsafe { core::ptr::copy_nonoverlapping(rows.as_ptr(), self.base.add(start), rows.len()) };
    }
}
