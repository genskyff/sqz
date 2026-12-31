use std::iter::StepBy;
use std::ops::Range;

use image::metadata::Orientation;

/// Metadata adjusted to the output, with EXIF as bare TIFF and XMP as XML
#[derive(Debug, Default)]
pub struct Metadata {
    pub icc: Option<Vec<u8>>,
    pub exif: Option<Vec<u8>>,
    pub xmp: Option<Vec<u8>>,
}

fn tiff_exif(raw: &[u8]) -> Option<&[u8]> {
    let tiff = raw.strip_prefix(b"Exif\0\0").unwrap_or(raw);
    (tiff.starts_with(b"II*\0") || tiff.starts_with(b"MM\0*")).then_some(tiff)
}

pub fn exif_orientation(raw: Option<&[u8]>) -> Orientation {
    raw.and_then(tiff_exif)
        .and_then(Orientation::from_exif_chunk)
        .unwrap_or(Orientation::NoTransforms)
}

/// Sets the output size and resets the orientation, or viewers would rotate upright pixels again
pub fn exif_for_output(raw: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut exif = tiff_exif(raw)?.to_vec();
    let _ = Orientation::remove_from_exif_chunk(&mut exif);
    set_exif_dimensions(&mut exif, width, height);
    Some(exif)
}

/// Rotation and mirroring as a transposition followed by flips
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reorientation {
    pub transpose: bool,
    pub flip_x: bool,
    pub flip_y: bool,
}

impl Reorientation {
    pub fn from_exif(value: u8) -> Self {
        Self {
            transpose: matches!(value, 5..=8),
            flip_x: matches!(value, 2 | 3 | 6 | 7),
            flip_y: matches!(value, 3 | 4 | 7 | 8),
        }
    }

    pub fn then(mut self, next: Self) -> Self {
        if next.transpose {
            std::mem::swap(&mut self.flip_x, &mut self.flip_y);
        }
        Self {
            transpose: self.transpose ^ next.transpose,
            flip_x: self.flip_x ^ next.flip_x,
            flip_y: self.flip_y ^ next.flip_y,
        }
    }
}

/// Like [`exif_for_output`], and moves MWG regions by `regions`
pub fn xmp_for_output(
    raw: &[u8],
    width: u32,
    height: u32,
    regions: Reorientation,
) -> Option<Vec<u8>> {
    // Some writers pad XMP with NUL, which iTXt in PNG does not allow
    let mut xml = std::str::from_utf8(raw)
        .ok()?
        .trim_end_matches('\0')
        .to_owned();
    for (name, value) in [
        ("tiff:Orientation", 1),
        ("tiff:ImageWidth", width),
        ("tiff:ImageLength", height),
        ("exif:PixelXDimension", width),
        ("exif:PixelYDimension", height),
    ] {
        set_values(&mut xml, name, &value.to_string());
    }
    // MWG regions refer to the image before its EXIF orientation is applied
    if regions != Reorientation::default() {
        edit_elements(&mut xml, "mwg-rs:Area", |area| {
            reorient_area(area, regions, (width, height));
        });
    }
    edit_elements(&mut xml, "mwg-rs:AppliedToDimensions", |dims| {
        let pixel = value(dims, "stDim:unit").is_none_or(|unit| unit == "pixel");
        // Swapped sizes without a rotation mean that the regions are stale; do not hide that
        let stale = regions == Reorientation::default()
            && value(dims, "stDim:w")
                .zip(value(dims, "stDim:h"))
                .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                .is_some_and(|(w, h)| (w > h && width < height) || (w < h && width > height));
        if pixel && !stale {
            set_values(dims, "stDim:w", &width.to_string());
            set_values(dims, "stDim:h", &height.to_string());
        }
    });
    Some(xml.into_bytes())
}

/// None if it stays as it is; a circle keeps its diameter, which is relative to the short edge
fn reorient_area(
    area: &mut String,
    turn: Reorientation,
    (width, height): (u32, u32),
) -> Option<()> {
    // The spec only has normalized, but some software writes pixels
    let (extent_x, extent_y) = match value(area, "stArea:unit") {
        None | Some("normalized") => (1.0, 1.0),
        Some("pixel") => (f64::from(width), f64::from(height)),
        Some(_) => return None,
    };
    let field = |name| value(area, name).map(str::to_owned);
    let (mut x, mut y) = (field("stArea:x")?, field("stArea:y")?);
    let (mut w, mut h) = (field("stArea:w"), field("stArea:h"));
    if turn.transpose {
        std::mem::swap(&mut x, &mut y);
        std::mem::swap(&mut w, &mut h);
    }
    let mirror = |v: &str, extent: f64| Some(coordinate(extent - v.parse::<f64>().ok()?));
    if turn.flip_x {
        x = mirror(&x, extent_x)?;
    }
    if turn.flip_y {
        y = mirror(&y, extent_y)?;
    }
    for (name, value) in [
        ("stArea:x", Some(x)),
        ("stArea:y", Some(y)),
        ("stArea:w", w),
        ("stArea:h", h),
    ] {
        if let Some(value) = value {
            set_values(area, name, &value);
        }
    }
    Some(())
}

/// 6 decimals of a normalized coordinate are far less than a pixel
fn coordinate(v: f64) -> String {
    let text = format!("{v:.6}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Sets the size after scaling and multiplies MWG regions given in pixels by `scale`
pub fn xmp_for_resized(xmp: &[u8], width: u32, height: u32, scale: f64) -> Option<Vec<u8>> {
    let resized = xmp_for_output(xmp, width, height, Reorientation::default())?;
    let mut xml = String::from_utf8(resized).ok()?;
    edit_elements(&mut xml, "mwg-rs:Area", |area| {
        if value(area, "stArea:unit") != Some("pixel") {
            return;
        }
        for name in ["stArea:x", "stArea:y", "stArea:w", "stArea:h", "stArea:d"] {
            if let Some(v) = value(area, name).and_then(|v| v.parse::<f64>().ok()) {
                set_values(area, name, &coordinate(v * scale));
            }
        }
    });
    Some(xml.into_bytes())
}

/// Applies `edit` to each `<name ...>` element, through `/>` or `</name>`
fn edit_elements(xml: &mut String, name: &str, edit: impl Fn(&mut String)) {
    let open = format!("<{name}");
    let close = format!("</{name}>");
    let mut from = 0;
    while let Some(found) = xml[from..].find(&open) {
        let start = from + found;
        from = start + open.len();
        // Skip names that only start with this one
        if !xml[from..].starts_with(|c: char| c.is_whitespace() || c == '>' || c == '/') {
            continue;
        }
        let Some(tag_end) = xml[from..].find('>').map(|i| from + i + 1) else {
            break;
        };
        let end = if xml[..tag_end].ends_with("/>") {
            tag_end
        } else {
            let Some(i) = xml[tag_end..].find(&close) else {
                break;
            };
            tag_end + i + close.len()
        };
        let mut element = xml[start..end].to_owned();
        edit(&mut element);
        xml.replace_range(start..end, &element);
        from = start + element.len();
    }
}

/// Finds `name="v"`, `name='v'` or `<name>v</name>`, but not at the end of a longer name
fn value_range(xml: &str, name: &str, from: usize) -> Option<Range<usize>> {
    let in_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':');
    xml[from..].match_indices(name).find_map(|(at, _)| {
        let (before, after) = (&xml[..from + at], from + at + name.len());
        let (start, close) = match &xml.as_bytes()[after..] {
            [b'>', ..]
                if before
                    .strip_suffix('<')
                    .is_some_and(|b| !b.ends_with(in_name)) =>
            {
                (after + 1, '<')
            }
            [b'=', quote @ (b'"' | b'\''), ..] if !before.ends_with(in_name) => {
                (after + 2, char::from(*quote))
            }
            _ => return None,
        };
        Some(start..start + xml[start..].find(close)?)
    })
}

fn value<'x>(xml: &'x str, name: &str) -> Option<&'x str> {
    value_range(xml, name, 0).map(|range| xml[range].trim())
}

fn set_values(xml: &mut String, name: &str, value: &str) {
    let mut from = 0;
    while let Some(range) = value_range(xml, name, from) {
        from = range.start + value.len();
        xml.replace_range(range, value);
    }
}

const IMAGE_WIDTH: u16 = 0x0100;
const IMAGE_LENGTH: u16 = 0x0101;
const EXIF_IFD: u16 = 0x8769;
const PIXEL_X_DIMENSION: u16 = 0xA002;
const PIXEL_Y_DIMENSION: u16 = 0xA003;

/// Edits the size entries of IFD0 and the Exif IFD in place, without adding any
pub fn set_exif_dimensions(exif: &mut [u8], width: u32, height: u32) {
    let big_endian = exif.starts_with(b"MM");
    let mut tiff = Tiff {
        data: exif,
        big_endian,
    };
    let Some(ifd0) = tiff.u32(4) else { return };
    let mut exif_ifd = None;
    for entry in tiff.entries(ifd0 as usize) {
        match tiff.u16(entry) {
            Some(IMAGE_WIDTH) => tiff.set_dimension(entry, width),
            Some(IMAGE_LENGTH) => tiff.set_dimension(entry, height),
            Some(EXIF_IFD) => exif_ifd = tiff.u32(entry + 8),
            _ => {}
        }
    }
    let Some(exif_ifd) = exif_ifd else { return };
    for entry in tiff.entries(exif_ifd as usize) {
        match tiff.u16(entry) {
            Some(PIXEL_X_DIMENSION) => tiff.set_dimension(entry, width),
            Some(PIXEL_Y_DIMENSION) => tiff.set_dimension(entry, height),
            _ => {}
        }
    }
}

struct Tiff<'a> {
    data: &'a mut [u8],
    big_endian: bool,
}

impl Tiff<'_> {
    /// Bytes in big-endian order, whatever the file uses
    fn read<const N: usize>(&self, at: usize) -> Option<[u8; N]> {
        let mut bytes = *self.data.get(at..)?.first_chunk()?;
        if !self.big_endian {
            bytes.reverse();
        }
        Some(bytes)
    }

    fn write<const N: usize>(&mut self, at: usize, mut bytes: [u8; N]) {
        if !self.big_endian {
            bytes.reverse();
        }
        self.data[at..at + N].copy_from_slice(&bytes);
    }

    fn u16(&self, at: usize) -> Option<u16> {
        self.read(at).map(u16::from_be_bytes)
    }

    fn u32(&self, at: usize) -> Option<u32> {
        self.read(at).map(u32::from_be_bytes)
    }

    /// Offsets of the 12-byte entries, or none if the table is out of bounds
    fn entries(&self, ifd: usize) -> StepBy<Range<usize>> {
        let start = ifd.saturating_add(2);
        let count = self.u16(ifd).map_or(0, usize::from);
        let end = start.saturating_add(count * 12);
        let end = if end <= self.data.len() { end } else { start };
        (start..end).step_by(12)
    }

    /// A single SHORT or LONG is stored inline; a SHORT that is too small becomes a LONG
    fn set_dimension(&mut self, entry: usize, value: u32) {
        const SHORT: u16 = 3;
        const LONG: u16 = 4;
        if self.u32(entry + 4) != Some(1) {
            return;
        }
        match (self.u16(entry + 2), u16::try_from(value)) {
            (Some(SHORT), Ok(short)) => {
                self.write(entry + 8, short.to_be_bytes());
                self.write(entry + 10, [0; 2]);
            }
            (Some(SHORT | LONG), _) => {
                self.write(entry + 2, LONG.to_be_bytes());
                self.write(entry + 8, value.to_be_bytes());
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::ROTATED_TIFF;

    #[test]
    fn exif_for_output_resets_orientation_and_strips_prefix() {
        let prefixed = [&b"Exif\0\0"[..], ROTATED_TIFF].concat();
        for raw in [ROTATED_TIFF, &prefixed[..]] {
            let out = exif_for_output(raw, 4, 8).unwrap();
            assert!(out.starts_with(b"II*\0"));
            assert_eq!(out.len(), ROTATED_TIFF.len());
            assert_eq!(
                Orientation::from_exif_chunk(&out),
                Some(Orientation::NoTransforms)
            );
        }
        assert_eq!(exif_for_output(b"not exif", 4, 8), None);
    }

    /// TIFF and the offsets of its four size entries, all SHORT except for ImageLength
    fn tiff_with_dimensions(big_endian: bool) -> (Vec<u8>, [usize; 4]) {
        let mut t = Vec::new();
        let u16b = |v: u16| {
            if big_endian {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let u32b = |v: u32| {
            if big_endian {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let entry = |t: &mut Vec<u8>, tag: u16, kind: u16, value: u32| {
            t.extend(u16b(tag));
            t.extend(u16b(kind));
            t.extend(u32b(1));
            if kind == 3 {
                t.extend(u16b(value as u16));
                t.extend([0, 0]);
            } else {
                t.extend(u32b(value));
            }
        };
        t.extend(if big_endian { *b"MM\0*" } else { *b"II*\0" });
        t.extend(u32b(8));
        // IFD0 at 8 takes 2 + 4*12 + 4 = 54 bytes, so the Exif IFD is at 62
        t.extend(u16b(4));
        entry(&mut t, IMAGE_WIDTH, 3, 5712);
        entry(&mut t, IMAGE_LENGTH, 4, 4284);
        entry(&mut t, 0x0112, 3, 6);
        entry(&mut t, EXIF_IFD, 4, 62);
        t.extend(u32b(0));
        t.extend(u16b(2));
        entry(&mut t, PIXEL_X_DIMENSION, 3, 5712);
        entry(&mut t, PIXEL_Y_DIMENSION, 3, 4284);
        t.extend(u32b(0));
        (t, [10, 22, 64, 76])
    }

    #[test]
    fn exif_for_output_sets_dimensions() {
        for big_endian in [false, true] {
            let (raw, [width, length, pixel_x, pixel_y]) = tiff_with_dimensions(big_endian);
            // The height does not fit a SHORT
            let mut out = exif_for_output(&raw, 4284, 70000).unwrap();
            assert_eq!(out.len(), raw.len());
            assert_eq!(
                Orientation::from_exif_chunk(&out),
                Some(Orientation::NoTransforms)
            );
            let tiff = Tiff {
                data: &mut out,
                big_endian,
            };
            let value = |entry: usize| match tiff.u16(entry + 2) {
                Some(3) => (3, u32::from(tiff.u16(entry + 8).unwrap())),
                kind => (kind.unwrap(), tiff.u32(entry + 8).unwrap()),
            };
            assert_eq!(value(width), (3, 4284));
            assert_eq!(value(length), (4, 70000));
            assert_eq!(value(pixel_x), (3, 4284));
            assert_eq!(value(pixel_y), (4, 70000));
        }
    }

    #[test]
    fn exif_for_output_ignores_truncated_ifd() {
        let (raw, _) = tiff_with_dimensions(false);
        let out = exif_for_output(&raw[..40], 1, 1).unwrap();
        assert_eq!(out, raw[..40]);
    }

    #[test]
    fn xmp_for_output_rewrites_orientation_and_dimensions() {
        let xmp = concat!(
            r#"<rdf:Description tiff:Orientation="6" exif:PixelXDimension='5712'"#,
            r#" xtiff:Orientation="6">"#,
            "<exif:PixelYDimension>4284</exif:PixelYDimension>",
            "<stDim:w>5712</stDim:w></rdf:Description>\0\0",
        );
        let out = xmp_for_output(xmp.as_bytes(), 4284, 5712, Reorientation::from_exif(6)).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                r#"<rdf:Description tiff:Orientation="1" exif:PixelXDimension='4284'"#,
                r#" xtiff:Orientation="6">"#,
                "<exif:PixelYDimension>5712</exif:PixelYDimension>",
                "<stDim:w>5712</stDim:w></rdf:Description>",
            )
        );
        assert_eq!(
            xmp_for_output(b"\xff\xfe<x/>", 1, 1, Reorientation::default()),
            None
        );
    }

    #[test]
    fn reorientation_composes() {
        let exif = Reorientation::from_exif;
        assert_eq!(exif(1), Reorientation::default());
        assert_eq!(exif(6).then(exif(6)), exif(3));
        assert_eq!(exif(6).then(exif(8)), exif(1));
        // Mirroring and then turning 90° clockwise is a transverse
        assert_eq!(exif(2).then(exif(6)), exif(7));
        assert_eq!(exif(4).then(exif(6)), exif(5));
    }

    #[test]
    fn reorientation_matches_image_apply_orientation() {
        use image::{DynamicImage, Rgba, RgbaImage};
        let (w, h) = (3u32, 2u32);
        let src = RgbaImage::from_fn(w, h, |x, y| Rgba([x as u8, y as u8, 0, 255]));
        for value in 1..=8 {
            let mut img = DynamicImage::ImageRgba8(src.clone());
            img.apply_orientation(Orientation::from_exif(value).unwrap());
            let out = img.into_rgba8();
            let t = Reorientation::from_exif(value);
            for (sx, sy) in [(0, 0), (2, 0), (0, 1)] {
                let (mut x, mut y, mut ex, mut ey) = (sx, sy, w - 1, h - 1);
                if t.transpose {
                    (x, y, ex, ey) = (y, x, ey, ex);
                }
                if t.flip_x {
                    x = ex - x;
                }
                if t.flip_y {
                    y = ey - y;
                }
                assert_eq!(
                    out.get_pixel(x, y).0[..2],
                    [sx as u8, sy as u8],
                    "orientation {value}"
                );
            }
        }
    }

    #[test]
    fn xmp_regions_follow_rotation() {
        // Elements, with coordinates from before the rotation
        let apple = concat!(
            r#"<mwg-rs:Regions rdf:parseType="Resource"><mwg-rs:RegionList><rdf:Seq>"#,
            r#"<rdf:li rdf:parseType="Resource"><mwg-rs:Area rdf:parseType="Resource">"#,
            "<stArea:y>0.519</stArea:y><stArea:w>0.118</stArea:w>",
            "<stArea:x>0.6126</stArea:x><stArea:h>0.158</stArea:h>",
            "<stArea:unit>normalized</stArea:unit></mwg-rs:Area></rdf:li></rdf:Seq>",
            r#"</mwg-rs:RegionList><mwg-rs:AppliedToDimensions rdf:parseType="Resource">"#,
            "<stDim:h>4284</stDim:h><stDim:w>5712</stDim:w><stDim:unit>pixel</stDim:unit>",
            "</mwg-rs:AppliedToDimensions></mwg-rs:Regions>",
        );
        let out =
            xmp_for_output(apple.as_bytes(), 4284, 5712, Reorientation::from_exif(6)).unwrap();
        // 90° clockwise: (x, y) → (1 - y, x), width and height swapped
        assert_eq!(
            String::from_utf8(out).unwrap(),
            apple
                .replace("<stArea:y>0.519<", "<stArea:y>0.6126<")
                .replace("<stArea:w>0.118<", "<stArea:w>0.158<")
                .replace("<stArea:x>0.6126<", "<stArea:x>0.481<")
                .replace("<stArea:h>0.158<", "<stArea:h>0.118<")
                .replace("<stDim:h>4284<", "<stDim:h>5712<")
                .replace("<stDim:w>5712<", "<stDim:w>4284<")
        );

        // Attributes, including a circle
        let spec = concat!(
            r#"<mwg-rs:AppliedToDimensions stDim:w="4288" stDim:h="2848" stDim:unit="pixel"/>"#,
            r#"<mwg-rs:Area stArea:x="0.2" stArea:y="0.25" stArea:w="0.06" stArea:h="0.09" stArea:unit="normalized"/>"#,
            r#"<mwg-rs:Area stArea:x="0.3" stArea:y="0.4" stArea:d="0.1" stArea:unit="normalized"/>"#,
        );
        // 90° counterclockwise: (x, y) → (y, 1 - x)
        let out = xmp_for_output(spec.as_bytes(), 2848, 4288, Reorientation::from_exif(8)).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                r#"<mwg-rs:AppliedToDimensions stDim:w="2848" stDim:h="4288" stDim:unit="pixel"/>"#,
                r#"<mwg-rs:Area stArea:x="0.25" stArea:y="0.8" stArea:w="0.09" stArea:h="0.06" stArea:unit="normalized"/>"#,
                r#"<mwg-rs:Area stArea:x="0.4" stArea:y="0.7" stArea:d="0.1" stArea:unit="normalized"/>"#,
            )
        );

        // Without a rotation, regions stay and a size that was only scaled is updated
        let out = xmp_for_output(spec.as_bytes(), 4288, 2848, Reorientation::default()).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), spec);
        let out = xmp_for_output(spec.as_bytes(), 2144, 1424, Reorientation::default()).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            spec.replace(
                r#"stDim:w="4288" stDim:h="2848""#,
                r#"stDim:w="2144" stDim:h="1424""#
            )
        );
    }

    #[test]
    fn xmp_for_resized_scales_dimensions_and_pixel_regions() {
        // Stored as 4000×3000, turned 90° clockwise to 3000×4000, then scaled to 1200×1600
        let stored = concat!(
            r#"<rdf:Description tiff:Orientation="6" tiff:ImageWidth="4000" tiff:ImageLength="3000"/>"#,
            r#"<mwg-rs:AppliedToDimensions stDim:w="4000" stDim:h="3000" stDim:unit="pixel"/>"#,
            r#"<mwg-rs:Area stArea:x="0.2" stArea:y="0.25" stArea:w="0.06" stArea:h="0.09" stArea:unit="normalized"/>"#,
            r#"<mwg-rs:Area stArea:x="1000" stArea:y="600" stArea:w="200" stArea:h="100" stArea:unit="pixel"/>"#,
            r#"<mwg-rs:Area stArea:x="2000" stArea:y="1500" stArea:d="250" stArea:unit="pixel"/>"#,
        );
        let upright =
            xmp_for_output(stored.as_bytes(), 3000, 4000, Reorientation::from_exif(6)).unwrap();
        let out = xmp_for_resized(&upright, 1200, 1600, 0.4).unwrap();
        // Turning maps (x, y) to (3000 - y, x), scaling multiplies pixel coordinates by 0.4
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                r#"<rdf:Description tiff:Orientation="1" tiff:ImageWidth="1200" tiff:ImageLength="1600"/>"#,
                r#"<mwg-rs:AppliedToDimensions stDim:w="1200" stDim:h="1600" stDim:unit="pixel"/>"#,
                r#"<mwg-rs:Area stArea:x="0.75" stArea:y="0.2" stArea:w="0.09" stArea:h="0.06" stArea:unit="normalized"/>"#,
                r#"<mwg-rs:Area stArea:x="960" stArea:y="400" stArea:w="40" stArea:h="80" stArea:unit="pixel"/>"#,
                r#"<mwg-rs:Area stArea:x="600" stArea:y="800" stArea:d="100" stArea:unit="pixel"/>"#,
            )
        );
    }

    #[test]
    fn xmp_keeps_stale_regions() {
        // Rotated by software that did not update the regions, so the sizes are swapped
        let stale = concat!(
            r#"<mwg-rs:AppliedToDimensions stDim:w="5712" stDim:h="4284" stDim:unit="pixel"/>"#,
            r#"<mwg-rs:Area stArea:x="0.6" stArea:y="0.5" stArea:w="0.1" stArea:h="0.2" stArea:unit="normalized"/>"#,
        );
        let out = xmp_for_output(stale.as_bytes(), 4284, 5712, Reorientation::default()).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), stale);
    }
}
