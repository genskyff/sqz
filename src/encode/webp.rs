use anyhow::{Result, anyhow};
use zenwebp::{EncodeRequest, EncoderConfig, ImageMetadata, PixelLayout};

use super::{icc_matches, is_opaque};
use crate::decode::{Pixels, map_pixels};
use crate::meta::Metadata;

pub struct WebpJob {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    layout: PixelLayout,
    meta: Metadata,
}

impl WebpJob {
    pub fn new(width: u32, height: u32, pixels: Pixels, meta: Metadata) -> Self {
        // The encoder stores an alpha channel whenever it is given one
        let (pixels, layout) = match pixels {
            Pixels::Rgb(rgb) => (rgb, PixelLayout::Rgb8),
            Pixels::Rgba(rgba) if is_opaque(&rgba) => (
                map_pixels(&rgba, |[r, g, b, _]| [r, g, b]),
                PixelLayout::Rgb8,
            ),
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
        self.run(EncoderConfig::new_lossy().with_quality(f32::from(quality)))
    }

    pub fn lossless(&self) -> Result<Vec<u8>> {
        self.run(EncoderConfig::new_lossless())
    }

    fn run(&self, config: EncoderConfig) -> Result<Vec<u8>> {
        let meta = ImageMetadata {
            icc_profile: self.meta.icc.as_deref(),
            exif: self.meta.exif.as_deref(),
            xmp: self.meta.xmp.as_deref(),
        };
        EncodeRequest::new(&config, &self.pixels, self.layout, self.width, self.height)
            .with_metadata(meta)
            .encode()
            .map_err(|e| anyhow!("cannot encode WebP: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{InputFormat, decode, sniff};
    use crate::fixtures::{assert_has_rotated_metadata, gradient, rotated_metadata};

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
        let pixels = Pixels::Rgba(gradient(8, 4, 255));
        let job = WebpJob::new(8, 4, pixels, rotated_metadata());
        assert_has_rotated_metadata(&job.encode(80).unwrap());
        assert_has_rotated_metadata(&job.lossless().unwrap());
    }
}
