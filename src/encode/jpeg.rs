use anyhow::{Result, anyhow};
use zenjpeg::encoder::{
    ChromaSubsampling, EncoderConfig, Exif, OptimizationPreset, ParallelEncoding, PixelLayout,
    Quality, Unstoppable,
};

use super::{icc_matches, is_gray, is_opaque};
use crate::cli::Chroma;
use crate::decode::{Pixels, map_pixels};
use crate::meta::Metadata;

/// Longer EXIF makes the encoder fail, and longer XMP gets split into parts that are not valid XML
const MAX_EXIF_BYTES: usize = 65527;
const MAX_XMP_BYTES: usize = 65502;

pub struct JpegJob {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    layout: PixelLayout,
    chroma: ChromaSubsampling,
    parallel: bool,
    meta: Metadata,
}

impl JpegJob {
    pub fn new(
        width: u32,
        height: u32,
        pixels: Pixels,
        chroma: Chroma,
        background: [u8; 3],
        parallel: bool,
        meta: Metadata,
    ) -> Self {
        let allow_gray = meta.icc.as_ref().is_none_or(|p| icc_matches(p, true));
        let (pixels, layout) = match pixels {
            Pixels::Rgb(rgb) if allow_gray && is_gray::<3>(&rgb) => {
                (map_pixels(&rgb, |[v, _, _]| [v]), PixelLayout::Gray8Srgb)
            }
            Pixels::Rgb(rgb) => (rgb, PixelLayout::Rgb8Srgb),
            Pixels::Rgba(rgba) if !is_opaque(&rgba) => {
                (flatten(&rgba, background), PixelLayout::Rgb8Srgb)
            }
            Pixels::Rgba(rgba) if allow_gray && is_gray::<4>(&rgba) => (
                map_pixels(&rgba, |[v, _, _, _]| [v]),
                PixelLayout::Gray8Srgb,
            ),
            Pixels::Rgba(rgba) => (rgba, PixelLayout::Rgba8Srgb),
        };
        let gray = layout == PixelLayout::Gray8Srgb;
        Self {
            width,
            height,
            pixels,
            layout,
            chroma: match chroma {
                Chroma::C420 => ChromaSubsampling::Quarter,
                Chroma::C444 => ChromaSubsampling::None,
            },
            parallel,
            meta: Metadata {
                icc: meta.icc.filter(|p| icc_matches(p, gray)),
                exif: meta.exif.filter(|e| e.len() <= MAX_EXIF_BYTES),
                xmp: meta.xmp.filter(|x| x.len() <= MAX_XMP_BYTES),
            },
        }
    }

    pub fn encode(&self, quality: u8) -> Result<Vec<u8>> {
        self.encode_pixels(quality, &self.pixels)
    }

    pub fn encode_once(&mut self, quality: u8) -> Result<Vec<u8>> {
        let pixels = std::mem::take(&mut self.pixels);
        self.encode_pixels(quality, pixels)
    }

    fn encode_pixels(&self, quality: u8, pixels: impl AsRef<[u8]>) -> Result<Vec<u8>> {
        let q = Quality::ApproxMozjpeg(quality);
        let mut config = if self.layout == PixelLayout::Gray8Srgb {
            EncoderConfig::grayscale(q)
        } else {
            EncoderConfig::ycbcr(q, self.chroma)
        }
        .optimization(OptimizationPreset::JpegliProgressive)
        // Some decoders, such as the Claude API, reject progressive JPEG with restart markers
        .restart_mcu_rows(0);
        if self.parallel {
            config = config.parallel(ParallelEncoding::Auto);
        }
        let mut request = config.request();
        if let Some(icc) = &self.meta.icc {
            request = request.icc_profile(icc);
        }
        if let Some(exif) = &self.meta.exif {
            request = request.exif(Exif::raw(exif.as_slice()));
        }
        if let Some(xmp) = &self.meta.xmp {
            request = request.xmp(xmp);
        }
        let encode = || {
            let mut encoder = request.encode_from_bytes(self.width, self.height, self.layout)?;
            encoder.push_packed(pixels.as_ref(), Unstoppable)?;
            // Memory peaks in the entropy coding that follows
            drop(pixels);
            encoder.finish()
        };
        encode().map_err(|e| anyhow!("cannot encode JPEG: {e}"))
    }
}

fn flatten(rgba: &[u8], background: [u8; 3]) -> Vec<u8> {
    map_pixels(rgba, |[r, g, b, a]| {
        let a = u32::from(a);
        let blend = |v: u8, behind: u8| {
            ((u32::from(v) * a + u32::from(behind) * (255 - a) + 127) / 255) as u8
        };
        [
            blend(r, background[0]),
            blend(g, background[1]),
            blend(b, background[2]),
        ]
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::decode;
    use crate::fixtures::{
        ROTATED_TIFF, ROTATED_XMP, assert_has_rotated_metadata, gradient, rotated_metadata,
    };

    fn job(width: u32, height: u32, parallel: bool, meta: Metadata) -> JpegJob {
        let pixels = Pixels::Rgba(gradient(width, height, 255));
        JpegJob::new(
            width,
            height,
            pixels,
            Chroma::C420,
            [255; 3],
            parallel,
            meta,
        )
    }

    #[test]
    fn flatten_blends_alpha() {
        let px = [255, 0, 0, 0, 255, 0, 0, 255, 0, 0, 255, 128];
        assert_eq!(
            flatten(&px, [255, 255, 255]),
            [255, 255, 255, 255, 0, 0, 127, 127, 255]
        );
    }

    #[test]
    fn parallel_scans_give_the_same_jpeg_without_restart_markers() {
        let jpeg = job(64, 48, false, Metadata::default()).encode(80).unwrap();
        assert!(!jpeg.windows(2).any(|marker| marker == [0xFF, 0xDD]));
        let mut parallel = job(64, 48, true, Metadata::default());
        assert_eq!(parallel.encode(80).unwrap(), jpeg);
        assert_eq!(parallel.encode_once(80).unwrap(), jpeg);
    }

    #[test]
    fn writes_metadata_unless_too_large() {
        let encode = |meta| job(8, 4, false, meta).encode(80).unwrap();
        assert_has_rotated_metadata(&encode(rotated_metadata()));

        for (extra, fits) in [(0, true), (1, false)] {
            let mut exif = ROTATED_TIFF.to_vec();
            exif.resize(MAX_EXIF_BYTES + extra, 0);
            let mut xmp = ROTATED_XMP.to_vec();
            xmp.resize(MAX_XMP_BYTES + extra, b' ');
            let sizes = (exif.len(), xmp.len());
            let jpeg = encode(Metadata {
                icc: None,
                exif: Some(exif),
                xmp: Some(xmp),
            });
            let meta = decode(&jpeg, 1).unwrap().meta;
            assert_eq!(meta.exif.map(|exif| exif.len()), fits.then_some(sizes.0));
            assert_eq!(meta.xmp.map(|xmp| xmp.len()), fits.then_some(sizes.1));
        }
    }
}
