use anyhow::{Result, anyhow};
use zenwebp::{EncodeRequest, LosslessConfig, LossyConfig, PixelLayout};

use super::{icc_matches, is_opaque};
use crate::decode::Pixels;
use crate::meta::Metadata;

pub struct WebpJob<'a> {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    layout: PixelLayout,
    meta: Metadata<'a>,
}

impl<'a> WebpJob<'a> {
    pub fn new(width: u32, height: u32, pixels: Pixels, meta: Metadata<'a>) -> Self {
        // The encoder stores an alpha channel whenever it is given one
        let (pixels, layout) = match pixels {
            Pixels::Rgb(rgb) => (rgb, PixelLayout::Rgb8),
            Pixels::Rgba(rgba) if is_opaque(&rgba) => {
                let rgb = rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|&[r, g, b, _]| [r, g, b])
                    .collect();
                (rgb, PixelLayout::Rgb8)
            }
            Pixels::Rgba(rgba) => (rgba, PixelLayout::Rgba8),
        };
        Self {
            width,
            height,
            pixels,
            layout,
            meta: Metadata {
                icc: meta.icc.filter(|p| icc_matches(p, false)),
                ..meta
            },
        }
    }

    pub fn encode(&self, quality: u8) -> Result<Vec<u8>> {
        let config = LossyConfig::new().with_quality(f32::from(quality));
        let request =
            EncodeRequest::lossy(&config, &self.pixels, self.layout, self.width, self.height);
        self.finish(request)
    }

    pub fn lossless(&self) -> Result<Vec<u8>> {
        let config = LosslessConfig::new();
        let request =
            EncodeRequest::lossless(&config, &self.pixels, self.layout, self.width, self.height);
        self.finish(request)
    }

    fn finish<'r>(&self, mut request: EncodeRequest<'r>) -> Result<Vec<u8>>
    where
        'a: 'r,
    {
        if let Some(icc) = self.meta.icc {
            request = request.with_icc_profile(icc);
        }
        if let Some(exif) = self.meta.exif {
            request = request.with_exif(exif);
        }
        if let Some(xmp) = self.meta.xmp {
            request = request.with_xmp(xmp);
        }
        request
            .encode()
            .map_err(|e| anyhow!("cannot encode WebP: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{InputFormat, decode, sniff};
    use crate::meta::{ROTATED_TIFF, ROTATED_XMP};

    fn gradient(width: u32, height: u32, alpha: u8) -> Vec<u8> {
        (0..width * height)
            .flat_map(|i| {
                let (x, y) = (i % width, i / width);
                [
                    (x * 255 / width) as u8,
                    (y * 255 / height) as u8,
                    128,
                    alpha,
                ]
            })
            .collect()
    }

    #[test]
    fn roundtrip_keeps_size_and_alpha() {
        for alpha in [255, 128] {
            let src = gradient(48, 32, alpha);
            let webp = WebpJob::new(48, 32, Pixels::Rgba(src), Metadata::default())
                .encode(90)
                .unwrap();
            assert_eq!(sniff(&webp), Some(InputFormat::Webp));
            let out = decode(&webp, 1).unwrap();
            assert_eq!((out.width, out.height), (48, 32));
            assert!(
                out.pixels
                    .into_rgba()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| p[3].abs_diff(alpha) <= 2)
            );
        }
    }

    #[test]
    fn lower_quality_is_smaller() {
        let src = gradient(64, 64, 255);
        let job = WebpJob::new(64, 64, Pixels::Rgba(src), Metadata::default());
        assert!(job.encode(20).unwrap().len() < job.encode(95).unwrap().len());
    }

    #[test]
    fn lossless_keeps_pixels() {
        for alpha in [255, 128] {
            let src = gradient(48, 32, alpha);
            let webp = WebpJob::new(48, 32, Pixels::Rgba(src.clone()), Metadata::default())
                .lossless()
                .unwrap();
            assert_eq!(decode(&webp, 1).unwrap().pixels.into_rgba(), src);
        }
    }

    #[test]
    fn writes_metadata() {
        let meta = Metadata {
            icc: None,
            exif: Some(ROTATED_TIFF),
            xmp: Some(ROTATED_XMP),
        };
        let job = WebpJob::new(8, 4, Pixels::Rgba(gradient(8, 4, 255)), meta);
        for webp in [job.encode(80).unwrap(), job.lossless().unwrap()] {
            // Reading it back rotates it, so EXIF was written
            let out = decode(&webp, 1).unwrap();
            assert_eq!((out.width, out.height), (4, 8));
            assert!(out.exif.is_some());
            assert!(out.xmp.is_some());
        }
    }
}
