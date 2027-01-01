use std::f32::consts::PI;
use std::io::Cursor;

use anyhow::{Context, Result, anyhow, bail};
use heic::heif::{FourCC, HeifContainer, Item, ItemType, Transform};
use heic::{DecoderConfig, PixelLayout};
use image::codecs::png::PngDecoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbImage, RgbaImage};
use rayon::prelude::*;

use crate::meta::{
    Metadata, Reorientation, exif_for_output, exif_orientation, set_exif_dimensions,
    xmp_for_output, xmp_for_resized,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFormat {
    Png,
    Jpeg,
    Heic,
    Webp,
}

pub const UNSUPPORTED_INPUT: &str = "unsupported input format, expected PNG, JPEG, HEIC or WebP";

pub enum Pixels {
    Rgb(Vec<u8>),
    Rgba(Vec<u8>),
}

impl Pixels {
    pub fn into_rgba(self) -> Vec<u8> {
        match self {
            Self::Rgba(rgba) => rgba,
            Self::Rgb(rgb) => map_pixels(&rgb, |[r, g, b]| [r, g, b, 255]),
        }
    }
}

pub fn map_pixels<const A: usize, const B: usize>(
    pixels: &[u8],
    f: impl Fn([u8; A]) -> [u8; B],
) -> Vec<u8> {
    let mapped: Vec<_> = pixels.as_chunks().0.iter().map(|&p| f(p)).collect();
    mapped.into_flattened()
}

/// Pixels are upright, and EXIF and XMP agree with their orientation and size
pub struct Decoded {
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
    pub meta: Metadata,
}

impl Decoded {
    /// `regions` takes MWG regions from their recorded coordinates to the output pixels
    fn new(
        width: u32,
        height: u32,
        pixels: Pixels,
        icc: Option<Vec<u8>>,
        exif: Option<&[u8]>,
        xmp: Option<&[u8]>,
        regions: Reorientation,
    ) -> Self {
        Self {
            width,
            height,
            pixels,
            meta: Metadata {
                icc,
                exif: exif.and_then(|raw| exif_for_output(raw, width, height)),
                xmp: xmp.and_then(|raw| xmp_for_output(raw, width, height, regions)),
            },
        }
    }

    fn upright(
        mut img: DynamicImage,
        orientation: Orientation,
        icc: Option<Vec<u8>>,
        exif: Option<&[u8]>,
        xmp: Option<&[u8]>,
    ) -> Self {
        let turn = Reorientation::from_exif(orientation.to_exif());
        if !turn.transpose {
            img.apply_orientation(orientation);
        }
        let (mut width, mut height) = (img.width(), img.height());
        let mut pixels = if img.color().has_alpha() {
            Pixels::Rgba(img.into_rgba8().into_raw())
        } else {
            Pixels::Rgb(img.into_rgb8().into_raw())
        };
        if turn.transpose {
            pixels = match pixels {
                Pixels::Rgb(rgb) => Pixels::Rgb(transpose::<3>(&rgb, width as usize, turn)),
                Pixels::Rgba(rgba) => Pixels::Rgba(transpose::<4>(&rgba, width as usize, turn)),
            };
            (width, height) = (height, width);
        }
        Self::new(width, height, pixels, icc, exif, xmp, turn)
    }

    /// Scales the metadata too, and returns whether anything had to change
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn shrink_to_edge(&mut self, max_edge: u32) -> bool {
        let source = (self.width, self.height);
        let long = self.width.max(self.height);
        if long <= max_edge {
            return false;
        }
        let scaled = |v: u32| {
            let rounded =
                (u64::from(v) * u64::from(max_edge) + u64::from(long) / 2) / u64::from(long);
            (rounded as u32).max(1)
        };
        let (width, height) = (scaled(self.width), scaled(self.height));
        self.pixels = match &self.pixels {
            Pixels::Rgb(rgb) => Pixels::Rgb(resample::<3>(rgb, source, (width, height))),
            Pixels::Rgba(rgba) => Pixels::Rgba(resample::<4>(rgba, source, (width, height))),
        };
        (self.width, self.height) = (width, height);
        if let Some(exif) = &mut self.meta.exif {
            set_exif_dimensions(exif, width, height);
        }
        let scale = f64::from(max_edge) / f64::from(long);
        self.meta.xmp = self
            .meta
            .xmp
            .as_deref()
            .and_then(|xmp| xmp_for_resized(xmp, width, height, scale));
        true
    }
}

/// Turns by 90° like `image`, but in parallel and with far fewer cache misses
fn transpose<const C: usize>(pixels: &[u8], width: usize, turn: Reorientation) -> Vec<u8> {
    const BAND: usize = 16;
    let source = pixels.as_chunks::<C>().0;
    let height = source.len() / width;
    let mut out = vec![0; pixels.len()];
    out.par_chunks_mut(height * C * BAND)
        .enumerate()
        .for_each(|(band, rows)| {
            let rows = rows.as_chunks_mut::<C>().0;
            for (y, line) in source.chunks_exact(width).enumerate() {
                let to = if turn.flip_x { height - 1 - y } else { y };
                for (i, row) in rows.chunks_exact_mut(height).enumerate() {
                    let x = band * BAND + i;
                    row[to] = line[if turn.flip_y { width - 1 - x } else { x }];
                }
            }
        });
    out
}

/// Lanczos3 downscaling on premultiplied alpha, or transparent colors would bleed into edges
fn resample<const C: usize>(pixels: &[u8], from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
    const ROWS_PER_STEP: usize = 16;
    let columns = lanczos3_weights(from.0, to.0);
    let rows = lanczos3_weights(from.1, to.1);
    let source_row = from.0 as usize * C;
    let narrow_row = to.0 as usize * 4;
    let out_row = to.0 as usize * C;

    let mut out = vec![0u8; out_row * rows.len()];
    let band = rows.len().div_ceil(rayon::current_num_threads()).max(32);
    out.par_chunks_mut(out_row * band)
        .zip(rows.par_chunks(band))
        .for_each(|(out, rows)| {
            // Only the narrowed rows in reach are kept, as all of them take far more than the image
            let mut window: Vec<f32> = Vec::new();
            let (mut start, mut end) = (rows[0].0, rows[0].0);
            let mut sums = vec![0f32; narrow_row];
            for (out, rows) in out
                .chunks_mut(out_row * ROWS_PER_STEP)
                .zip(rows.chunks(ROWS_PER_STEP))
            {
                window.drain(..(rows[0].0 - start) * narrow_row);
                start = rows[0].0;
                let kept = window.len();
                let (top, weights) = &rows[rows.len() - 1];
                let next = top + weights.len();
                window.resize((next - start) * narrow_row, 0.0);
                window[kept..]
                    .par_chunks_mut(narrow_row)
                    .zip(pixels[end * source_row..].par_chunks(source_row))
                    .with_min_len(32)
                    .for_each_init(
                        || vec![[0f32; 4]; from.0 as usize],
                        |scratch, (out, src)| narrow::<C>(src, scratch, &columns, out),
                    );
                end = next;

                for (out, (top, weights)) in out.chunks_exact_mut(out_row).zip(rows) {
                    sums.fill(0.0);
                    let lines = window[(top - start) * narrow_row..].chunks_exact(narrow_row);
                    for (line, w) in lines.zip(weights) {
                        for (sum, v) in sums.iter_mut().zip(line) {
                            *sum += v * w;
                        }
                    }
                    unpremultiply::<C>(&sums, out);
                }
            }
        });
    out
}

type Weights = Vec<(usize, Vec<f32>)>;

fn narrow<const C: usize>(
    src: &[u8],
    scratch: &mut [[f32; 4]],
    columns: &Weights,
    out: &mut [f32],
) {
    for (p, s) in scratch.iter_mut().zip(src.as_chunks::<C>().0) {
        // Rounds exactly like opaque RGBA
        let a = if C == 4 { f32::from(s[3]) } else { 255.0 };
        *p = [
            f32::from(s[0]) * a,
            f32::from(s[1]) * a,
            f32::from(s[2]) * a,
            a,
        ];
    }
    for (o, (left, weights)) in out.as_chunks_mut::<4>().0.iter_mut().zip(columns) {
        let mut sum = [0f32; 4];
        for (p, w) in scratch[*left..].iter().zip(weights) {
            for c in 0..4 {
                sum[c] += p[c] * w;
            }
        }
        *o = sum;
    }
}

fn unpremultiply<const C: usize>(sums: &[f32], out: &mut [u8]) {
    let pixels = out.as_chunks_mut::<C>().0.iter_mut();
    for (o, p) in pixels.zip(sums.as_chunks::<4>().0) {
        let a = p[3];
        // Fully transparent pixels stay 0, and `as` clamps Lanczos overshoot to 0-255
        if a >= 0.5 {
            let color = |c: f32| (c / a + 0.5) as u8;
            o[..3].copy_from_slice(&[color(p[0]), color(p[1]), color(p[2])]);
            if C == 4 {
                o[3] = (a + 0.5) as u8;
            }
        }
    }
}

/// First input index and normalized weights per output pixel, as when `image` downscales by Lanczos3
fn lanczos3_weights(from: u32, to: u32) -> Weights {
    let sinc = |t: f32| {
        if t == 0.0 {
            1.0
        } else {
            (t * PI).sin() / (t * PI)
        }
    };
    let ratio = from as f32 / to as f32;
    let support = 3.0 * ratio;
    (0..to)
        .map(|i| {
            let center = (i as f32 + 0.5) * ratio;
            let left = ((center - support).floor() as usize).min(from as usize - 1);
            let right = ((center + support).ceil() as usize).clamp(left + 1, from as usize);
            let mut weights: Vec<f32> = (left..right)
                .map(|x| (x as f32 - (center - 0.5)) / ratio)
                .map(|t| {
                    if t.abs() < 3.0 {
                        sinc(t) * sinc(t / 3.0)
                    } else {
                        0.0
                    }
                })
                .collect();
            let sum: f32 = weights.iter().sum();
            weights.iter_mut().for_each(|w| *w /= sum);
            (left, weights)
        })
        .collect()
}

pub fn sniff(data: &[u8]) -> Option<InputFormat> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(InputFormat::Png);
    }
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(InputFormat::Jpeg);
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        return Some(InputFormat::Webp);
    }
    // ISO BMFF: box size, "ftyp", major brand, minor version, compatible brands
    if data.len() >= 16 && &data[4..8] == b"ftyp" {
        let box_len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let end = box_len.clamp(16, data.len());
        let (fields, _) = data[8..end].as_chunks::<4>();
        let has_hevc_brand = fields.iter().enumerate().any(|(i, b)| {
            i != 1 && matches!(b, b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx")
        });
        if has_hevc_brand {
            return Some(InputFormat::Heic);
        }
    }
    None
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub fn decode(data: &[u8], input_count: usize) -> Result<Decoded> {
    match sniff(data) {
        Some(InputFormat::Png) => decode_png(data),
        Some(InputFormat::Jpeg) => decode_jpeg(data),
        Some(InputFormat::Heic) => decode_heic(data, input_count),
        Some(InputFormat::Webp) => decode_webp(data),
        None => bail!("{UNSUPPORTED_INPUT}"),
    }
}

fn decode_png(data: &[u8]) -> Result<Decoded> {
    // What `ImageReader` does, but its decoder hides `is_apng`
    let decoder = PngDecoder::with_limits(Cursor::new(data), Limits::default())
        .context("cannot parse the image header")?;
    if decoder.is_apng()? {
        bail!("animated PNG is not supported");
    }
    decode_with_image(decoder)
}

fn decode_jpeg(data: &[u8]) -> Result<Decoded> {
    let decoder = ImageReader::with_format(Cursor::new(data), ImageFormat::Jpeg)
        .into_decoder()
        .context("cannot parse the image header")?;
    decode_with_image(decoder)
}

fn decode_with_image(mut decoder: impl ImageDecoder) -> Result<Decoded> {
    let icc = decoder.icc_profile().context("cannot read ICC")?;
    let exif = decoder.exif_metadata().context("cannot read EXIF")?;
    let xmp = decoder.xmp_metadata().context("cannot read XMP")?;
    let orientation = decoder
        .orientation()
        .context("cannot read the EXIF orientation")?;
    let img = DynamicImage::from_decoder(decoder).context("cannot decode the image")?;
    Ok(Decoded::upright(
        img,
        orientation,
        icc,
        exif.as_deref(),
        xmp.as_deref(),
    ))
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn decode_heic(data: &[u8], input_count: usize) -> Result<Decoded> {
    let info = heic::ImageInfo::from_bytes(data).map_err(|e| anyhow!("cannot parse HEIC: {e}"))?;
    let container = heic::heif::parse(data, &heic::Unstoppable)
        .map_err(|e| anyhow!("cannot parse HEIC: {e}"))?;
    let item = container
        .primary_item()
        .context("HEIC has no primary image")?;
    // Pixels come out upright, but iPhone MWG regions follow the EXIF orientation if there is one
    let regions = match exif_orientation(info.exif.as_deref()) {
        Orientation::NoTransforms => heic_reorientation(&item.transforms),
        orientation => Reorientation::from_exif(orientation.to_exif()),
    };
    let workers = rayon::current_num_threads();
    let threads = workers.div_ceil(input_count);
    // A single image converts to RGB faster in parallel, a batch takes less memory streamed
    let rgb_len = if threads < workers && !info.has_alpha {
        streaming_rgb_len(&container, &item)
    } else {
        None
    };
    let (width, height, pixels) = heic_pixels(data, threads, info.has_alpha, rgb_len)
        .map_err(|e| anyhow!("cannot decode HEIC: {e}"))?;
    Ok(Decoded::new(
        width,
        height,
        pixels,
        info.icc_profile,
        info.exif.as_deref(),
        info.xmp.as_deref(),
        regions,
    ))
}

fn heic_pixels(
    data: &[u8],
    threads: usize,
    alpha: bool,
    rgb_len: Option<usize>,
) -> heic::Result<(u32, u32, Pixels)> {
    let config = DecoderConfig::new();
    let request = config.decode_request(data).with_max_threads(threads);
    if alpha {
        let out = request.with_output_layout(PixelLayout::Rgba8).decode()?;
        return Ok((out.width, out.height, Pixels::Rgba(out.data)));
    }
    let request = request.with_output_layout(PixelLayout::Rgb8);
    if let Some(len) = rgb_len {
        let mut rgb = vec![0; len];
        let (w, h) = request.decode_into(&mut rgb)?;
        return Ok((w, h, Pixels::Rgb(rgb)));
    }
    let out = request.decode()?;
    Ok((out.width, out.height, Pixels::Rgb(out.data)))
}

fn streaming_rgb_len(container: &HeifContainer<'_>, item: &Item) -> Option<usize> {
    if item.item_type != ItemType::Grid || !item.transforms.is_empty() {
        return None;
    }
    let grid = container.get_item_data(item.id).ok()?;
    let &[_, flags, rows, cols] = grid.first_chunk()?;
    let (w, h) = item.dimensions?;
    // The limits heic applies to whole frames, checked before allocating for decode_into
    if !(1..=16384).contains(&w)
        || !(1..=16384).contains(&h)
        || DecoderConfig::estimate_memory(w, h, PixelLayout::Rgba8) > 1 << 30
    {
        return None;
    }
    let dims_match = if flags & 1 == 0 {
        grid.get(4..6)? == (w as u16).to_be_bytes() && grid.get(6..8)? == (h as u16).to_be_bytes()
    } else {
        grid.get(4..8)? == w.to_be_bytes() && grid.get(8..12)? == h.to_be_bytes()
    };
    let tiles = container.get_item_references(item.id, FourCC::DIMG);
    let tile = container.get_item(*tiles.first()?)?;
    let (tw, th) = tile.dimensions?;
    if !dims_match
        || tiles.len() != (usize::from(rows) + 1) * (usize::from(cols) + 1)
        || tile.hevc_config.is_none()
        || tw == 0
        || th == 0
        || tw % 2 != 0
        || th % 2 != 0
        || w.div_ceil(tw) != u32::from(cols) + 1
        || h.div_ceil(th) != u32::from(rows) + 1
    {
        return None;
    }
    Some(w as usize * h as usize * 3)
}

/// Combines imir and irot in the order heic applies them
fn heic_reorientation(transforms: &[Transform]) -> Reorientation {
    transforms.iter().fold(Reorientation::default(), |acc, t| {
        let step = match t {
            Transform::Mirror(mirror) if mirror.axis == 0 => Reorientation::from_exif(4),
            Transform::Mirror(_) => Reorientation::from_exif(2),
            Transform::Rotation(rotation) => Reorientation::from_exif(match rotation.angle {
                90 => 6,
                180 => 3,
                270 => 8,
                _ => 1,
            }),
            Transform::CleanAperture(_) => Reorientation::default(),
        };
        acc.then(step)
    })
}

fn decode_webp(data: &[u8]) -> Result<Decoded> {
    let decoder = zenwebp::WebPDecoder::new(data).map_err(|e| anyhow!("cannot parse WebP: {e}"))?;
    let info = decoder.info();
    if info.has_animation {
        bail!("animated WebP is not supported");
    }
    // Lossless files can have alpha their header denies, and stray frames make them look lossy
    let img = if info.is_lossy && !info.has_alpha && decoder.num_frames() == 0 {
        zenwebp::oneshot::decode_rgb(data)
            .map(|(rgb, w, h)| RgbImage::from_raw(w, h, rgb).map(DynamicImage::from))
    } else {
        zenwebp::oneshot::decode_rgba(data)
            .map(|(rgba, w, h)| RgbaImage::from_raw(w, h, rgba).map(DynamicImage::from))
    }
    .map_err(|e| anyhow!("cannot decode WebP: {e}"))?
    .context("WebP pixel data has the wrong length")?;
    let orientation = exif_orientation(info.exif.as_deref());
    Ok(Decoded::upright(
        img,
        orientation,
        info.icc_profile,
        info.exif.as_deref(),
        info.xmp.as_deref(),
    ))
}

#[cfg(test)]
mod tests {
    use image::imageops::{self, FilterType};

    use super::*;
    use crate::fixtures::{ROTATED_TIFF, noise, sample};

    #[test]
    fn sniff_formats() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n...."), Some(InputFormat::Png));
        assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE0]), Some(InputFormat::Jpeg));
        let heic = b"\x00\x00\x00\x18ftypmif1\x00\x00\x00\x00mif1heic";
        assert_eq!(sniff(heic), Some(InputFormat::Heic));
        let avif = b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00mif1avif";
        assert_eq!(sniff(avif), None);
        assert_eq!(
            sniff(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Some(InputFormat::Webp)
        );
        assert_eq!(sniff(b"RIFF\x24\x00\x00\x00WAVEfmt "), None);
        assert_eq!(sniff(b"GIF89a"), None);
    }

    #[test]
    fn animated_png_is_rejected() {
        /// Announces two frames
        const ACTL: &[u8] = b"\0\0\0\x08acTL\0\0\0\x02\0\0\0\0\xf3\x8d\x93\x70";
        let png = std::fs::read(sample("sample.png")).unwrap();
        // Right after the signature and IHDR
        let apng = [&png[..33], ACTL, &png[33..]].concat();
        let error = decode(&apng, 1).err().unwrap();
        assert_eq!(error.to_string(), "animated PNG is not supported");
    }

    #[test]
    fn heic_streams_only_matching_grids_without_transforms() {
        let data = std::fs::read(sample("sample.heic")).unwrap();
        let container = heic::heif::parse(&data, &heic::Unstoppable).unwrap();
        let mut item = container.primary_item().unwrap();
        assert_eq!(streaming_rgb_len(&container, &item), Some(4000 * 3000 * 3));
        item.dimensions = Some((3999, 3000));
        assert_eq!(streaming_rgb_len(&container, &item), None);
        item.dimensions = Some((4000, 3000));
        item.transforms
            .push(Transform::Rotation(heic::heif::ImageRotation { angle: 90 }));
        assert_eq!(streaming_rgb_len(&container, &item), None);
    }

    #[test]
    fn heic_batch_matches_single_image() {
        let data = std::fs::read(sample("sample.heic")).unwrap();
        let single = decode(&data, 1).unwrap();
        let batch = decode(&data, 2).unwrap();
        assert_eq!((batch.width, batch.height), (4000, 3000));
        assert_eq!(batch.meta.exif, single.meta.exif);
        let (Pixels::Rgb(a), Pixels::Rgb(b)) = (single.pixels, batch.pixels) else {
            panic!("opaque HEIC should decode to RGB");
        };
        assert!(a == b);
    }

    #[test]
    fn webp_applies_exif_orientation_with_or_without_prefix() {
        let tiff = ROTATED_TIFF;
        let prefixed = [&b"Exif\0\0"[..], tiff].concat();
        let rgb = vec![200u8; 8 * 4 * 3];
        let config = zenwebp::LossyConfig::new();
        for exif in [tiff, &prefixed[..]] {
            let webp =
                zenwebp::EncodeRequest::lossy(&config, &rgb, zenwebp::PixelLayout::Rgb8, 8, 4)
                    .with_exif(exif)
                    .encode()
                    .unwrap();
            let out = decode(&webp, 1).unwrap();
            assert_eq!((out.width, out.height), (4, 8));
        }
    }

    #[test]
    fn upright_matches_image() {
        let mut noise = noise();
        let rgba = RgbaImage::from_fn(37, 5, |_, _| [(); 4].map(|()| noise()).into());
        let rgba = DynamicImage::from(rgba);
        for img in [DynamicImage::from(rgba.to_rgb8()), rgba] {
            for orientation in (1..=8).filter_map(Orientation::from_exif) {
                let out = Decoded::upright(img.clone(), orientation, None, None, None);
                let mut expected = img.clone();
                expected.apply_orientation(orientation);
                let size = (expected.width(), expected.height());
                assert_eq!((out.width, out.height), size, "{orientation:?}");
                assert_eq!(
                    out.pixels.into_rgba(),
                    expected.into_rgba8().into_raw(),
                    "{orientation:?}"
                );
            }
        }
    }

    fn bare(width: u32, height: u32, rgba: Vec<u8>) -> Decoded {
        Decoded {
            width,
            height,
            pixels: Pixels::Rgba(rgba),
            meta: Metadata::default(),
        }
    }

    #[test]
    fn shrink_to_edge_scales_the_long_edge_down() {
        for ((width, height), max_edge, expected) in [
            ((80, 40), 40, Some((40, 20))),
            ((30, 90), 45, Some((15, 45))),
            // The short edge is rounded and keeps at least 1 pixel
            ((100, 33), 50, Some((50, 17))),
            ((200, 1), 10, Some((10, 1))),
            ((80, 40), 80, None),
            ((80, 40), 200, None),
        ] {
            let source: Vec<u8> = (0..width * height)
                .flat_map(|i| [(i % width) as u8, (i / width) as u8, 128, 255])
                .collect();
            let mut img = bare(width, height, source.clone());
            assert_eq!(img.shrink_to_edge(max_edge), expected.is_some());
            let (w, h) = expected.unwrap_or((width, height));
            assert_eq!((img.width, img.height), (w, h));
            let rgba = img.pixels.into_rgba();
            assert_eq!(rgba.len(), (w * h * 4) as usize);
            assert!(rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
            if expected.is_none() {
                assert_eq!(rgba, source);
            }
        }
    }

    /// Lanczos3 from `image` on premultiplied alpha
    fn reference(rgba: &[u8], from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
        let img = RgbaImage::from_raw(from.0, from.1, rgba.to_vec()).unwrap();
        let mut img = DynamicImage::ImageRgba8(img).into_rgba32f();
        for p in img.pixels_mut() {
            let [r, g, b, a] = &mut p.0;
            for c in [r, g, b] {
                *c *= *a;
            }
        }
        let mut out = imageops::resize(&img, to.0, to.1, FilterType::Lanczos3);
        for p in out.pixels_mut() {
            let [r, g, b, a] = &mut p.0;
            for c in [r, g, b] {
                *c = (*c / *a).min(1.0);
            }
        }
        DynamicImage::ImageRgba32F(out).into_rgba8().into_raw()
    }

    #[test]
    fn resample_matches_image_lanczos3() {
        let mut noise = noise();
        for (from, to) in [
            ((67, 41), (23, 14)),
            ((50, 37), (49, 36)),
            ((200, 3), (10, 1)),
            // Tall enough for several bands and many steps of the window
            ((16, 400), (10, 250)),
        ] {
            for opaque in [true, false] {
                let rgba: Vec<u8> = (0..from.0 * from.1)
                    .flat_map(|i| {
                        let alpha = if opaque { 255 } else { 40 + i % from.0 % 200 };
                        [noise(), noise(), noise(), alpha as u8]
                    })
                    .collect();
                let resized = resample::<4>(&rgba, from, to);
                if opaque {
                    let rgb = map_pixels(&rgba, |[r, g, b, _]| [r, g, b]);
                    assert_eq!(
                        Pixels::Rgb(resample::<3>(&rgb, from, to)).into_rgba(),
                        resized
                    );
                }
                let diff = resized
                    .iter()
                    .zip(&reference(&rgba, from, to))
                    .map(|(a, b)| a.abs_diff(*b))
                    .max();
                assert!(diff <= Some(1), "{from:?} → {to:?} {diff:?}");
            }
        }
    }

    #[test]
    fn shrink_to_edge_keeps_colors_next_to_transparency() {
        // 7 opaque columns next to 5 of transparent black, which must not darken the border
        let rgba = (0..12 * 3)
            .flat_map(|i| {
                if i % 12 < 7 {
                    [200, 100, 50, 255]
                } else {
                    [0; 4]
                }
            })
            .collect();
        let mut img = bare(12, 3, rgba);
        assert!(img.shrink_to_edge(4));
        let rgba = img.pixels.into_rgba();
        let pixels = rgba.as_chunks::<4>().0;
        assert!(pixels.iter().any(|p| (1..255).contains(&p[3])));
        assert!(
            pixels
                .iter()
                .filter(|p| p[3] > 0)
                .all(|p| p[..3] == [200, 100, 50])
        );
    }

    #[test]
    fn shrink_to_edge_measures_the_upright_image_and_updates_metadata() {
        // ImageWidth=80, ImageLength=40, Orientation=6: 40×80 when upright
        const TIFF: &[u8] = b"II*\0\x08\0\0\0\x03\0\
            \0\x01\x03\0\x01\0\0\0\x50\0\0\0\
            \x01\x01\x03\0\x01\0\0\0\x28\0\0\0\
            \x12\x01\x03\0\x01\0\0\0\x06\0\0\0\
            \0\0\0\0";
        const XMP: &[u8] = br#"<rdf:Description tiff:Orientation="6" tiff:ImageWidth="80" tiff:ImageLength="40"/>"#;
        let rgb = vec![200u8; 80 * 40 * 3];
        let config = zenwebp::LossyConfig::new();
        let webp = zenwebp::EncodeRequest::lossy(&config, &rgb, zenwebp::PixelLayout::Rgb8, 80, 40)
            .with_exif(TIFF)
            .with_xmp(XMP)
            .encode()
            .unwrap();
        let mut out = decode(&webp, 1).unwrap();
        assert_eq!((out.width, out.height), (40, 80));
        assert!(out.shrink_to_edge(40));
        assert_eq!((out.width, out.height), (20, 40));

        let exif = out.meta.exif.unwrap();
        assert_eq!(
            Orientation::from_exif_chunk(&exif),
            Some(Orientation::NoTransforms)
        );
        // The two size entries hold their values at bytes 18 and 30
        assert_eq!((exif[18], exif[30]), (20, 40));
        assert_eq!(
            String::from_utf8(out.meta.xmp.unwrap()).unwrap(),
            r#"<rdf:Description tiff:Orientation="1" tiff:ImageWidth="20" tiff:ImageLength="40"/>"#
        );
    }
}
