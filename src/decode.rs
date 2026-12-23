use std::f32::consts::PI;
use std::io::Cursor;

use anyhow::{Context, Result, anyhow, bail};
use heic::heif::{ColorInfo, FourCC, HeifContainer, Item, ItemType, Transform};
use heic::{DecoderConfig, PixelLayout};
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, RgbaImage};
use rayon::prelude::*;

use crate::meta::{
    Reorientation, exif_for_output, set_exif_dimensions, tiff_exif, xmp_for_output, xmp_for_resized,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputFormat {
    Png,
    Jpeg,
    Heic,
    Webp,
}

pub const UNSUPPORTED_INPUT: &str = "不支持的输入格式，仅支持 PNG、JPEG、HEIC、WebP";

pub enum Pixels {
    Rgb(Vec<u8>),
    Rgba(Vec<u8>),
}

impl Pixels {
    pub fn into_rgba(self) -> Vec<u8> {
        match self {
            Self::Rgba(rgba) => rgba,
            Self::Rgb(rgb) => rgb
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|&[r, g, b]| [r, g, b, 255])
                .collect(),
        }
    }
}

/// 像素已转正，EXIF 和 XMP 已同步方向和尺寸
pub struct Decoded {
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
    pub icc: Option<Vec<u8>>,
    pub exif: Option<Vec<u8>>,
    pub xmp: Option<Vec<u8>>,
}

impl Decoded {
    /// `regions`：MWG 区域从记录时的坐标系到输出像素的变换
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
            icc,
            exif: exif.and_then(|raw| exif_for_output(raw, width, height)),
            xmp: xmp.and_then(|raw| xmp_for_output(raw, width, height, regions)),
        }
    }

    /// 长边超过 `max_edge` 时等比缩小，元数据里的尺寸跟着改；返回缩小前的尺寸
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn shrink_to_edge(&mut self, max_edge: u32) -> Option<(u32, u32)> {
        let source = (self.width, self.height);
        let long = self.width.max(self.height);
        if long <= max_edge {
            return None;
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
        if let Some(exif) = &mut self.exif {
            set_exif_dimensions(exif, width, height);
        }
        let scale = f64::from(max_edge) / f64::from(long);
        self.xmp = self
            .xmp
            .as_deref()
            .and_then(|xmp| xmp_for_resized(xmp, width, height, scale));
        Some(source)
    }
}

/// Lanczos3 缩小，先横后竖，逐行并行；按预乘 alpha 加权，否则透明像素的颜色会渗进边缘
fn resample<const C: usize>(pixels: &[u8], from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
    let width = from.0 as usize;
    let new_row = to.0 as usize * 4;
    let columns = lanczos3_weights(from.0, to.0);
    let rows = lanczos3_weights(from.1, to.1);

    let mut narrowed = vec![0f32; new_row * from.1 as usize];
    narrowed
        .par_chunks_mut(new_row)
        .zip(pixels.par_chunks(width * C))
        .for_each_init(
            || vec![[0f32; 4]; width],
            |line, (out, src)| {
                for (p, s) in line.iter_mut().zip(src.as_chunks::<C>().0) {
                    // 与不透明 RGBA 保持相同的舍入结果
                    let a = if C == 4 { f32::from(s[3]) } else { 255.0 };
                    *p = [
                        f32::from(s[0]) * a,
                        f32::from(s[1]) * a,
                        f32::from(s[2]) * a,
                        a,
                    ];
                }
                for (o, (left, weights)) in out.as_chunks_mut::<4>().0.iter_mut().zip(&columns) {
                    let mut sum = [0f32; 4];
                    for (p, w) in line[*left..].iter().zip(weights) {
                        for c in 0..4 {
                            sum[c] += p[c] * w;
                        }
                    }
                    *o = sum;
                }
            },
        );

    let stride = to.0 as usize * C;
    let mut out = vec![0u8; stride * to.1 as usize];
    out.par_chunks_mut(stride).zip(&rows).for_each_init(
        || vec![0f32; new_row],
        |sums, (out, (top, weights))| {
            sums.fill(0.0);
            let lines = narrowed[top * new_row..].chunks_exact(new_row);
            for (line, w) in lines.zip(weights) {
                for (sum, v) in sums.iter_mut().zip(line) {
                    *sum += v * w;
                }
            }
            let pixels = out.as_chunks_mut::<C>().0.iter_mut();
            for (o, p) in pixels.zip(sums.as_chunks::<4>().0) {
                let a = p[3];
                // 加 0.5 再截断即四舍五入，越界的值由 as 截到 0-255；全透明的像素留 0
                if a >= 0.5 {
                    let color = |c: f32| (c / a + 0.5) as u8;
                    o[..3].copy_from_slice(&[color(p[0]), color(p[1]), color(p[2])]);
                    if C == 4 {
                        o[3] = (a + 0.5) as u8;
                    }
                }
            }
        },
    );
    out
}

/// 每个输出像素的起始输入下标和归一化权重，只用于缩小；取样位置和窗口同 image 的 Lanczos3
fn lanczos3_weights(from: u32, to: u32) -> Vec<(usize, Vec<f32>)> {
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
    // ISO BMFF：[box size][ftyp][major brand][minor version][compatible brands...]
    if data.len() >= 16 && &data[4..8] == b"ftyp" {
        let box_len = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let end = box_len.clamp(16, data.len());
        let (fields, _) = data[8..end].as_chunks::<4>();
        // 第 1 个字段是 minor version，不是 brand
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
        Some(InputFormat::Png) => decode_with_image(data, ImageFormat::Png),
        Some(InputFormat::Jpeg) => decode_with_image(data, ImageFormat::Jpeg),
        Some(InputFormat::Heic) => {
            decode_heic(data, rayon::current_num_threads().div_ceil(input_count))
        }
        Some(InputFormat::Webp) => decode_webp(data),
        None => bail!("{UNSUPPORTED_INPUT}"),
    }
}

fn decode_with_image(data: &[u8], image_format: ImageFormat) -> Result<Decoded> {
    let mut decoder = ImageReader::with_format(Cursor::new(data), image_format)
        .into_decoder()
        .context("解析图片头失败")?;
    let icc = decoder.icc_profile().context("读取 ICC 失败")?;
    let exif = decoder.exif_metadata().context("读取 EXIF 失败")?;
    let xmp = decoder.xmp_metadata().context("读取 XMP 失败")?;
    let orientation = decoder.orientation().context("读取 EXIF 方向失败")?;
    let mut img = DynamicImage::from_decoder(decoder).context("解码失败")?;
    img.apply_orientation(orientation);
    let rgba = img.into_rgba8();
    Ok(Decoded::new(
        rgba.width(),
        rgba.height(),
        Pixels::Rgba(rgba.into_raw()),
        icc,
        exif.as_deref(),
        xmp.as_deref(),
        Reorientation::from_exif(orientation.to_exif()),
    ))
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn decode_heic(data: &[u8], threads: usize) -> Result<Decoded> {
    let container =
        heic::heif::parse(data, &heic::Unstoppable).map_err(|e| anyhow!("HEIC 解析失败：{e}"))?;
    let item = container.primary_item().context("HEIC 缺少主图")?;
    let (width, height, pixels) =
        heic_pixels(data, &container, &item, threads).map_err(|e| anyhow!("HEIC 解码失败：{e}"))?;
    let icc = match item.color_info {
        Some(ColorInfo::IccProfile(icc)) => Some(icc),
        _ => None,
    };
    // 与 heic 一样读取首个有效的可选元数据项
    let exif = container
        .item_infos
        .iter()
        .filter(|info| info.item_type == FourCC(*b"Exif"))
        .find_map(|info| {
            let raw = container.get_item_data(info.item_id).ok()?;
            // TIFF 偏移量从偏移字段结束处算起
            let offset = u32::from_be_bytes(*raw.first_chunk()?) as usize;
            let start = 4usize.checked_add(offset)?;
            (start < raw.len()).then_some((raw, start))
        });
    let exif = exif.as_ref().map(|(raw, start)| &raw[*start..]);
    let xmp = container
        .item_infos
        .iter()
        .filter(|info| {
            info.item_type == FourCC(*b"mime")
                && (info.content_type.contains("xmp") || info.content_type.contains("rdf+xml"))
        })
        .find_map(|info| container.get_item_data(info.item_id).ok());
    // 像素已按 irot/imir 转正，iPhone 的 MWG 区域优先按 EXIF 方向换算
    let regions = exif
        .and_then(tiff_exif)
        .and_then(Orientation::from_exif_chunk)
        .filter(|&o| o != Orientation::NoTransforms)
        .map_or_else(
            || heic_reorientation(&item.transforms),
            |o| Reorientation::from_exif(o.to_exif()),
        );
    Ok(Decoded::new(
        width,
        height,
        pixels,
        icc,
        exif,
        xmp.as_deref(),
        regions,
    ))
}

fn heic_pixels(
    data: &[u8],
    container: &HeifContainer<'_>,
    item: &Item,
    threads: usize,
) -> heic::Result<(u32, u32, Pixels)> {
    let config = DecoderConfig::new();
    if let Some(len) = streaming_rgb_len(container, item, threads) {
        let mut rgb = vec![0; len];
        let (w, h) = config
            .decode_request(data)
            .with_output_layout(PixelLayout::Rgb8)
            .decode_into(&mut rgb)?;
        return Ok((w, h, Pixels::Rgb(rgb)));
    }

    let frame = config.decode_to_frame(data)?;
    let pixels = if frame.alpha_plane.is_some() {
        Pixels::Rgba(frame.to_rgba()?)
    } else {
        Pixels::Rgb(frame.to_rgb()?)
    };
    Ok((frame.cropped_width(), frame.cropped_height(), pixels))
}

fn streaming_rgb_len(container: &HeifContainer<'_>, item: &Item, threads: usize) -> Option<usize> {
    if item.item_type != ItemType::Grid || !item.transforms.is_empty() {
        return None;
    }
    let grid = container.get_item_data(item.id).ok()?;
    let &[_, flags, rows, cols] = grid.first_chunk()?;
    // 流式解码只并行处理一行，列数不足时整帧更快
    if usize::from(cols) + 1 < threads {
        return None;
    }
    if container
        .find_all_auxiliary_items(item.id)
        .iter()
        .any(|(_, urn)| {
            urn.starts_with("urn:mpeg:hevc:2015:auxid:1")
                || urn.starts_with("urn:mpeg:mpegB:cicp:systems:auxiliary:alpha")
        })
    {
        return None;
    }
    let (w, h) = item.dimensions?;
    // decode_into 预分配前沿用 heic 整帧解码的尺寸和内存上限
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

/// 按 heic 的解码顺序组合 imir、irot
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
    let info = zenwebp::ImageInfo::from_webp(data).map_err(|e| anyhow!("WebP 解析失败：{e}"))?;
    if info.has_animation {
        bail!("不支持动图 WebP");
    }
    let (rgba, width, height) =
        zenwebp::oneshot::decode_rgba(data).map_err(|e| anyhow!("WebP 解码失败：{e}"))?;
    // WebP 解码不应用 EXIF 方向；有的写入方给 EXIF 带上 JPEG 式前缀
    let orientation = info
        .exif
        .as_deref()
        .and_then(tiff_exif)
        .and_then(Orientation::from_exif_chunk)
        .unwrap_or(Orientation::NoTransforms);
    let rgba = RgbaImage::from_raw(width, height, rgba).context("WebP 像素数据长度不符")?;
    let mut img = DynamicImage::ImageRgba8(rgba);
    img.apply_orientation(orientation);
    let rgba = img.into_rgba8();
    Ok(Decoded::new(
        rgba.width(),
        rgba.height(),
        Pixels::Rgba(rgba.into_raw()),
        info.icc_profile,
        info.exif.as_deref(),
        info.xmp.as_deref(),
        Reorientation::from_exif(orientation.to_exif()),
    ))
}

/// `assets/` 下样张的路径
#[cfg(test)]
pub fn sample(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join(name)
}

#[cfg(test)]
mod tests {
    use image::imageops::{self, FilterType};

    use super::*;
    use crate::meta::ROTATED_TIFF;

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
    fn heic_streams_only_matching_grids_with_enough_columns() {
        let data = std::fs::read(sample("sample.heic")).unwrap();
        let container = heic::heif::parse(&data, &heic::Unstoppable).unwrap();
        let mut item = container.primary_item().unwrap();
        assert_eq!(
            streaming_rgb_len(&container, &item, 8),
            Some(4000 * 3000 * 3)
        );
        assert_eq!(streaming_rgb_len(&container, &item, 16), None);
        item.dimensions = Some((3999, 3000));
        assert_eq!(streaming_rgb_len(&container, &item, 4), None);
        item.dimensions = Some((4000, 3000));
        item.transforms
            .push(Transform::Rotation(heic::heif::ImageRotation { angle: 90 }));
        assert_eq!(streaming_rgb_len(&container, &item, 4), None);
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

    fn bare(width: u32, height: u32, rgba: Vec<u8>) -> Decoded {
        Decoded {
            width,
            height,
            pixels: Pixels::Rgba(rgba),
            icc: None,
            exif: None,
            xmp: None,
        }
    }

    #[test]
    fn shrink_to_edge_scales_the_long_edge_down() {
        for ((width, height), max_edge, expected) in [
            ((80, 40), 40, Some((40, 20))),
            ((30, 90), 45, Some((15, 45))),
            // 短边四舍五入，至少留 1 像素
            ((100, 33), 50, Some((50, 17))),
            ((200, 1), 10, Some((10, 1))),
            // 不超过上限的原样不动，不放大
            ((80, 40), 80, None),
            ((80, 40), 200, None),
        ] {
            let source: Vec<u8> = (0..width * height)
                .flat_map(|i| [(i % width) as u8, (i / width) as u8, 128, 255])
                .collect();
            let mut img = bare(width, height, source.clone());
            assert_eq!(
                img.shrink_to_edge(max_edge),
                expected.map(|_| (width, height))
            );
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

    /// image 的 Lanczos3，按预乘 alpha 缩放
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
        let mut state = 5u32;
        let mut noise = || {
            state = state.wrapping_mul(1103515245).wrapping_add(12345) & 0x7fff_ffff;
            (state >> 16) as u8
        };
        for (from, to) in [
            ((67, 41), (23, 14)),
            ((50, 37), (49, 36)),
            ((200, 3), (10, 1)),
        ] {
            // 一张不透明，一张 alpha 沿横向平缓变化
            for opaque in [true, false] {
                let rgba: Vec<u8> = (0..from.0 * from.1)
                    .flat_map(|i| {
                        let alpha = if opaque { 255 } else { 40 + i % from.0 % 200 };
                        [noise(), noise(), noise(), alpha as u8]
                    })
                    .collect();
                let resized = resample::<4>(&rgba, from, to);
                if opaque {
                    let rgb: Vec<_> = rgba
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .flat_map(|p| &p[..3])
                        .copied()
                        .collect();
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
        // 左 7 列不透明、右 5 列透明黑：不按预乘 alpha 重采样，交界处会掺进黑色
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
        assert_eq!(img.shrink_to_edge(4), Some((12, 3)));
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
        // ImageWidth=80、ImageLength=40、Orientation=6：转正后是 40×80 的竖图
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
        assert_eq!(out.shrink_to_edge(40), Some((40, 80)));
        assert_eq!((out.width, out.height), (20, 40));

        let exif = out.exif.unwrap();
        assert_eq!(
            Orientation::from_exif_chunk(&exif),
            Some(Orientation::NoTransforms)
        );
        // 两个尺寸条目的值分别在第 18、30 字节
        assert_eq!((exif[18], exif[30]), (20, 40));
        assert_eq!(
            String::from_utf8(out.xmp.unwrap()).unwrap(),
            r#"<rdf:Description tiff:Orientation="1" tiff:ImageWidth="20" tiff:ImageLength="40"/>"#
        );
    }
}
