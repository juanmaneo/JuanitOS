// SPDX-License-Identifier: BSD-3-Clause
//! How an Intel Mac's Startup Manager (the Option-key boot picker) shows
//! the JuanitOS volume: a name and an icon instead of "EFI Boot".
//!
//! Apple's firmware boots `System/Library/CoreServices/boot.efi` from a
//! volume nobody blessed before trying `EFI/BOOT/BOOTX64.EFI`, and shows
//! it with the label images and the icon it finds around that file. The
//! formats come from rEFIt's notes (refit.sourceforge.net/info/vollabel.html)
//! and OpenCore, which reads the same files (`OcBootManagementLib`'s
//! `BootEntryInfo.c`, `Utilities/disklabel`, `AppleIcon.h`); PureDarwin
//! ships the same set. The files land on the ESP through
//! [`dom0::MAC_FILES`]; `docs/mac.md` has the rest of the story.

use std::path::Path;

use jos_gfx::color::THEME;
use jos_gfx::image::Rect;
use jos_gfx::png::encode;
use jos_gfx::{font, icons, Image, Rgba};
use juanitos_core::dom0;
use juanitos_core::fsops::FsOps;

/// The name the picker shows (`.disk_label.contentDetails`, and what the
/// label images say).
pub const LABEL: &str = "JuanitOS";

/// A `.disk_label` is 12 pixels high at 1x (24 at 2x, `.disk_label_2x`).
const LABEL_HEIGHT: i32 = 12;

/// The widest label Apple renders, at 1x.
const LABEL_MAX_WIDTH: i32 = 340;

/// Type byte of a paletted `.disk_label`: every Intel Mac reads it (type 2,
/// BGRA, is for recent firmware only).
const LABEL_PALETTED: u8 = 1;

/// The sixteen palette indices Apple's own labels use, from no ink to full
/// ink: the firmware draws index `CLUT[k]` with intensity `k / 15` and
/// maps anything else to full ink.
const CLUT: [u8; 16] = [
    0x00, 0xf6, 0xf7, 0x2a, 0xf8, 0xf9, 0x55, 0xfa, 0xfb, 0x80, 0xfc, 0xfd, 0xab, 0xfe, 0xff, 0xd6,
];

/// The volume label image `text` at `scale` (1 for `.disk_label`, 2 for
/// `.disk_label_2x`): a type byte, big-endian width and height, then one
/// palette index per pixel. Like Apple's, the text has 2 pixels (at 1x)
/// of margin left and right; the capitals go from 2 to 9 pixels down,
/// leaving room for descenders.
pub fn disk_label(text: &str, scale: i32) -> Vec<u8> {
    let height = LABEL_HEIGHT * scale;
    let width = (font::text_width(text, scale) + 4 * scale).min(LABEL_MAX_WIDTH * scale);
    let mut ink = Image::new(width as u32, height as u32, Rgba::rgb(0, 0, 0));
    font::draw_text(
        &mut ink,
        2 * scale,
        2 * scale,
        text,
        scale,
        Rgba::rgb(0xff, 0xff, 0xff),
    );
    let mut out = vec![LABEL_PALETTED];
    out.extend_from_slice(&(width as u16).to_be_bytes());
    out.extend_from_slice(&(height as u16).to_be_bytes());
    out.extend(
        ink.pixels()
            .iter()
            .map(|p| CLUT.get(ink_level(p.r)).copied().unwrap_or(0)),
    );
    out
}

/// The palette step (0 to 15) for a pixel the text covers by `coverage`
/// (0 to 255). The coverage is raised by a third first: unhinted, the stems of 7-pixel
/// capitals are under a pixel wide and would never reach full ink, where
/// Apple's hinted Helvetica does.
fn ink_level(coverage: u8) -> usize {
    (usize::from(coverage) * 4 / 3).min(255) >> 4
}

/// What the firmware draws for a `.disk_label`: white ink with the label's
/// intensity as alpha. `None` for anything but a well-formed paletted label.
pub fn decode_label(bytes: &[u8]) -> Option<Image> {
    let (&kind, rest) = bytes.split_first()?;
    let (width, rest) = rest.split_first_chunk::<2>()?;
    let (height, pixels) = rest.split_first_chunk::<2>()?;
    let (width, height) = (u16::from_be_bytes(*width), u16::from_be_bytes(*height));
    if kind != LABEL_PALETTED || pixels.len() != usize::from(width) * usize::from(height) {
        return None;
    }
    let mut img = Image::new(width.into(), height.into(), Rgba::TRANSPARENT);
    let w = usize::from(width);
    for (i, &index) in pixels.iter().enumerate() {
        let level = CLUT.iter().position(|&c| c == index).unwrap_or(15);
        img.blend(
            (i % w) as i32,
            (i / w) as i32,
            Rgba::new(0xff, 0xff, 0xff, (level * 17) as u8),
        );
    }
    Some(img)
}

/// The volume icon artwork at `size` pixels: the JuanitOS mark on a dark
/// rounded tile, drawn at each size rather than scaled.
pub fn icon(size: u32) -> Image {
    let s = size as f32;
    let mut img = Image::new(size, size, Rgba::TRANSPARENT);
    let margin = (s * 0.06) as i32;
    let side = size as i32 - 2 * margin;
    img.rounded_rect(Rect::new(margin, margin, side, side), s * 0.2, THEME.dim);
    let border = (s * 0.015).max(1.0) as i32;
    img.rounded_rect(
        Rect::new(
            margin + border,
            margin + border,
            side - 2 * border,
            side - 2 * border,
        ),
        s * 0.2 - border as f32,
        THEME.highlight,
    );
    let half = (size / 2) as i32;
    icons::draw_logo(
        &mut img,
        half,
        half,
        (s * 0.32) as i32,
        THEME.text,
        THEME.accent,
    );
    img
}

/// `.VolumeIcon.icns`: the 128-pixel icon as `it32` (RLE channels) with
/// its `t8mk` alpha mask, which is what 2008-2011 Macs draw, and the same
/// icon as PNG (`ic07`; `ic08` and `ic13`, 128@2x, at 256 pixels) for
/// later firmware and macOS's Finder.
pub fn volume_icon() -> Vec<u8> {
    let small = icon(128);
    let large = png(&icon(256));
    icns(&[
        (*b"it32", it32(&small)),
        (*b"t8mk", small.pixels().iter().map(|p| p.a).collect()),
        (*b"ic07", png(&small)),
        (*b"ic08", large.clone()),
        (*b"ic13", large),
    ])
}

/// `img` as a PNG file. Encoding into memory only fails for an empty
/// image, which none of these are.
pub fn png(img: &Image) -> Vec<u8> {
    encode(img).unwrap_or_default()
}

/// An ICNS container: `icns`, the total length, then each record as its
/// type, its length (header included) and its data, all big-endian.
fn icns(records: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let len = 8 + records.iter().map(|(_, d)| 8 + d.len()).sum::<usize>();
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&(len as u32).to_be_bytes());
    for (kind, data) in records {
        out.extend_from_slice(kind);
        out.extend_from_slice(&((8 + data.len()) as u32).to_be_bytes());
        out.extend_from_slice(data);
    }
    out
}

/// `it32` data: four zero bytes, then the red, green and blue planes, each
/// run-length encoded on its own.
fn it32(img: &Image) -> Vec<u8> {
    let mut out = vec![0; 4];
    for plane in [|p: &Rgba| p.r, |p: &Rgba| p.g, |p: &Rgba| p.b] {
        let bytes: Vec<u8> = img.pixels().iter().map(plane).collect();
        out.extend(icns_rle(&bytes));
    }
    out
}

/// The ICNS run-length code: a control byte below 0x80 is followed by that
/// many plus one literal bytes; from 0x80 up, the next byte repeats the
/// control byte minus 125 times (3 to 130).
fn icns_rle(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut literal = Vec::new();
    while let Some(&first) = data.first() {
        let run = data.iter().take(130).take_while(|&&b| b == first).count();
        let step = if run >= 3 {
            flush_literal(&mut out, &mut literal);
            out.extend([(run + 125) as u8, first]);
            run
        } else {
            literal.push(first);
            if literal.len() == 128 {
                flush_literal(&mut out, &mut literal);
            }
            1
        };
        data = data.get(step..).unwrap_or_default();
    }
    flush_literal(&mut out, &mut literal);
    out
}

fn flush_literal(out: &mut Vec<u8>, literal: &mut Vec<u8>) {
    if let Some(n) = literal.len().checked_sub(1) {
        out.push(n as u8);
        out.append(literal);
    }
}

/// `SystemVersion.plist` next to the boot file, as PureDarwin ships it:
/// firmware and boot pickers read the product name and version from it.
pub fn system_version_plist(version: &str, build: &str) -> String {
    let key = |k: &str, v: &str| format!("\t<key>{k}</key>\n\t<string>{}</string>\n", xml(v));
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n{}{}{}{}</dict>\n</plist>\n",
        key("ProductBuildVersion", build),
        key("ProductName", LABEL),
        key("ProductUserVisibleVersion", version),
        key("ProductVersion", version),
    )
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The contents of [`dom0::MAC_FILES`], in its order: icon, label, 2x label, label text, version.
pub fn files(version: &str, build: &str) -> [Vec<u8>; 5] {
    [
        volume_icon(),
        disk_label(LABEL, 1),
        disk_label(LABEL, 2),
        LABEL.as_bytes().to_vec(),
        system_version_plist(version, build).into_bytes(),
    ]
}

/// Write [`files`] under `dir`: where they go in a dom0 root, or (`esp`)
/// where they go on an ESP.
pub fn install(
    fs: &FsOps,
    dir: &Path,
    esp: bool,
    version: &str,
    build: &str,
) -> anyhow::Result<()> {
    let files = files(version, build);
    for ((src, dst), bytes) in dom0::MAC_FILES.iter().zip(&files) {
        let rel = if esp {
            dst
        } else {
            src.trim_start_matches('/')
        };
        fs.write_bytes(&dir.join(rel), bytes)?;
    }
    Ok(())
}

/// A mock-up of the picker's JuanitOS entry at 2x, for the documentation:
/// the 256-pixel icon above the decoded `.disk_label_2x`. The firmware
/// chooses the real background and text colour.
pub fn preview() -> Image {
    const W: u32 = 480;
    const H: u32 = 400;
    let mut img = Image::new(W, H, Rgba::rgb(0x3a, 0x3d, 0x42));
    img.draw_image(&icon(256), (W as i32 - 256) / 2, 48);
    let label = decode_label(&disk_label(LABEL, 2)).unwrap_or(Image::new(0, 0, Rgba::TRANSPARENT));
    img.draw_image(&label, (W as i32 - label.width() as i32) / 2, 48 + 256 + 24);
    img
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    fn header(label: &[u8]) -> (u8, usize, usize) {
        (
            label[0],
            usize::from(u16::from_be_bytes([label[1], label[2]])),
            usize::from(u16::from_be_bytes([label[3], label[4]])),
        )
    }

    #[test]
    fn labels_are_paletted_images_in_apples_grey_ramp() {
        for scale in [1, 2] {
            let label = disk_label(LABEL, scale);
            let (kind, w, h) = header(&label);
            assert_eq!(kind, 1);
            assert_eq!(h, 12 * scale as usize);
            let text = font::text_width(LABEL, scale) as usize;
            assert_eq!(w, text + 4 * scale as usize);
            assert_eq!(label.len(), 5 + w * h);
            let pixels = &label[5..];
            assert!(pixels.iter().all(|p| CLUT.contains(p)));
            assert!(pixels.contains(&0xd6), "full ink somewhere");
            // Nothing in the margins left and right.
            for row in pixels.chunks(w) {
                assert_eq!(row[0], 0);
                assert_eq!(row[w - 1], 0);
            }
            // Nothing above the capitals.
            assert!(pixels[..w * scale as usize].iter().all(|&p| p == 0));
        }
        let (_, w1, _) = header(&disk_label(LABEL, 1));
        let (_, w2, _) = header(&disk_label(LABEL, 2));
        assert!(w2.abs_diff(2 * w1) <= 2, "{w1} {w2}");
        // Apple's labels stop at 340 pixels.
        let long = "JuanitOS ".repeat(20);
        assert_eq!(header(&disk_label(&long, 1)).1, 340);
        assert_eq!(header(&disk_label(&long, 2)).1, 680);
    }

    #[test]
    fn labels_decode_to_what_was_drawn() {
        let label = disk_label(LABEL, 2);
        let (_, w, h) = header(&label);
        let img = decode_label(&label).unwrap();
        assert_eq!((img.width() as usize, img.height() as usize), (w, h));
        for (p, index) in img.pixels().iter().zip(&label[5..]) {
            let level = CLUT.iter().position(|c| c == index).unwrap();
            assert_eq!(p.a as usize, level * 17);
        }
        // Indices outside the ramp are full ink, as on the firmware.
        let odd = decode_label(&[1, 0, 2, 0, 1, 0x00, 0x42]).unwrap();
        assert_eq!(odd.get(0, 0).unwrap().a, 0);
        assert_eq!(odd.get(1, 0).unwrap(), Rgba::rgb(0xff, 0xff, 0xff));
        // Not a paletted label, or not a whole one.
        for bad in [
            &[2, 0, 1, 0, 1, 0][..],
            &[1, 0, 2, 0, 1, 0],
            &[1, 0, 1, 0],
            &[1, 0],
            &[],
        ] {
            assert!(decode_label(bad).is_none(), "{bad:?}");
        }
    }

    /// The decoder Apple's firmware runs on each `it32` plane.
    fn unrle(mut data: &[u8], len: usize) -> (Vec<u8>, &[u8]) {
        let mut out = Vec::new();
        while out.len() < len {
            let control = data[0];
            if control < 0x80 {
                let n = usize::from(control) + 1;
                out.extend_from_slice(&data[1..=n]);
                data = &data[n + 1..];
            } else {
                out.extend(std::iter::repeat_n(data[1], usize::from(control) - 125));
                data = &data[2..];
            }
        }
        assert_eq!(out.len(), len, "a run crosses the end of the plane");
        (out, data)
    }

    #[test]
    fn rle_round_trips_and_splits_long_runs() {
        assert!(icns_rle(&[]).is_empty());
        assert_eq!(icns_rle(&[7; 200]), [0xff, 7, 0x80 + 67, 7]);
        assert_eq!(icns_rle(&[1, 2, 2, 3]), [3, 1, 2, 2, 3]);
        assert_eq!(icns_rle(&[1, 5, 5, 5]), [0, 1, 0x80, 5]);
        let ramp: Vec<u8> = (0..300).map(|i| (i % 251) as u8).collect();
        let packed = icns_rle(&ramp);
        assert_eq!(packed[0], 127);
        assert_eq!(packed[129], 127);
        let mut mixed = ramp.clone();
        mixed.extend([9; 131]);
        mixed.extend([4, 4]);
        for data in [ramp, mixed] {
            let packed = icns_rle(&data);
            assert_eq!(unrle(&packed, data.len()), (data, &[][..]));
        }
    }

    /// `(type, data)` of each record of an ICNS file.
    fn records(icns: &[u8]) -> Vec<(String, &[u8])> {
        assert_eq!(&icns[..4], b"icns");
        assert_eq!(
            u32::from_be_bytes(icns[4..8].try_into().unwrap()) as usize,
            icns.len()
        );
        let mut rest = &icns[8..];
        let mut out = Vec::new();
        while !rest.is_empty() {
            let len = u32::from_be_bytes(rest[4..8].try_into().unwrap()) as usize;
            out.push((
                String::from_utf8_lossy(&rest[..4]).into_owned(),
                &rest[8..len],
            ));
            rest = &rest[len..];
        }
        out
    }

    /// Width and height from a PNG's IHDR.
    fn png_size(png: &[u8]) -> (u32, u32) {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        (
            u32::from_be_bytes(png[16..20].try_into().unwrap()),
            u32::from_be_bytes(png[20..24].try_into().unwrap()),
        )
    }

    #[test]
    fn the_volume_icon_has_classic_and_png_records() {
        let icns = volume_icon();
        let recs = records(&icns);
        let kinds: Vec<&str> = recs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(kinds, ["it32", "t8mk", "ic07", "ic08", "ic13"]);
        let small = icon(128);
        let it32 = recs[0].1;
        assert_eq!(&it32[..4], [0; 4]);
        let mut planes = &it32[4..];
        for channel in 0..3 {
            let (plane, rest) = unrle(planes, 128 * 128);
            let want: Vec<u8> = small
                .pixels()
                .iter()
                .map(|p| [p.r, p.g, p.b][channel])
                .collect();
            assert_eq!(plane, want, "channel {channel}");
            planes = rest;
        }
        assert!(planes.is_empty());
        let mask = recs[1].1;
        assert_eq!(mask.len(), 128 * 128);
        assert_eq!(mask[0], 0, "transparent corners");
        assert_eq!(mask[64 * 128 + 64], 255, "an opaque middle");
        assert_eq!(png_size(recs[2].1), (128, 128));
        assert_eq!(png_size(recs[3].1), (256, 256));
        assert_eq!(recs[3].1, recs[4].1);
    }

    #[test]
    fn the_icon_is_the_logo_on_a_tile() {
        let img = icon(256);
        assert_eq!(img.get(0, 0).unwrap().a, 0);
        assert_eq!(img.get(128, 128 - 40), Some(THEME.accent), "the top cube");
        assert_eq!(img.get(20, 128), Some(THEME.highlight));
    }

    #[test]
    fn the_version_plist_names_juanitos() {
        let plist = system_version_plist("0.1 <beta>", "FreeBSD 15.1 & co");
        assert!(plist.starts_with("<?xml version=\"1.0\""));
        assert!(plist.contains("<key>ProductName</key>\n\t<string>JuanitOS</string>"));
        assert!(plist
            .contains("<key>ProductUserVisibleVersion</key>\n\t<string>0.1 &lt;beta&gt;</string>"));
        assert!(plist.contains("<string>FreeBSD 15.1 &amp; co</string>"));
        assert!(plist.ends_with("</dict>\n</plist>\n"));
    }

    #[test]
    fn the_files_follow_the_esp_layout() {
        let files = files("1.0", "15.1-RELEASE");
        let by_name = |name: &str| {
            let i = dom0::MAC_FILES
                .iter()
                .position(|(_, dst)| dst.ends_with(name))
                .unwrap();
            &files[i]
        };
        assert_eq!(&by_name(".VolumeIcon.icns")[..4], b"icns");
        assert_eq!(by_name(".disk_label"), &disk_label(LABEL, 1));
        assert_eq!(by_name(".disk_label_2x"), &disk_label(LABEL, 2));
        assert_eq!(by_name(".disk_label.contentDetails"), b"JuanitOS");
        assert!(String::from_utf8_lossy(by_name("SystemVersion.plist")).contains("1.0"));
    }

    #[test]
    fn the_preview_shows_the_icon_and_the_label() {
        let img = preview();
        assert_eq!((img.width(), img.height()), (480, 400));
        let bg = img.get(0, 0).unwrap();
        assert_eq!(img.get(240, 48 + 128 - 40), Some(THEME.accent));
        // Label ink in the band below the icon.
        let band = (48 + 256 + 24..48 + 256 + 48).flat_map(|y| (0..480).map(move |x| (x, y)));
        assert!(band
            .filter_map(|(x, y)| img.get(x, y))
            .any(|p| p != bg && p.r == p.g && p.g == p.b));
    }
}
