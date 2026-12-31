mod jpeg;
mod png;
mod webp;

use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::cli::Cli;
use crate::decode::Pixels;
use crate::meta::Metadata;
use jpeg::JpegJob;
pub use png::Effort;
use png::PngJob;
use webp::WebpJob;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    Jpeg,
    Png,
    Webp,
}

impl OutputFormat {
    pub fn extension(self) -> &'static str {
        match self {
            OutputFormat::Jpeg => "jpg",
            OutputFormat::Png => "png",
            OutputFormat::Webp => "webp",
        }
    }

    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => Some(OutputFormat::Jpeg),
            "png" => Some(OutputFormat::Png),
            "webp" => Some(OutputFormat::Webp),
            _ => None,
        }
    }

    /// Default lowest and highest quality for -s; above 95, lossy formats grow sharply without a visible gain
    pub fn size_mode_bounds(self) -> (u8, u8) {
        match self {
            OutputFormat::Jpeg | OutputFormat::Webp => (1, 95),
            OutputFormat::Png => (30, 100),
        }
    }
}

pub enum Encoder {
    Jpeg(JpegJob),
    Png(PngJob),
    Webp(WebpJob),
}

#[cfg_attr(feature = "hotpath", hotpath::measure_all)]
impl Encoder {
    pub fn new(
        format: OutputFormat,
        cli: &Cli,
        width: u32,
        height: u32,
        pixels: Pixels,
        meta: Metadata,
    ) -> Self {
        match format {
            OutputFormat::Jpeg => Encoder::Jpeg(JpegJob::new(
                width,
                height,
                pixels,
                cli.chroma,
                cli.background,
                // In a batch, threads that wait for scans would start more files and take more memory
                cli.inputs.len() == 1,
                meta,
            )),
            OutputFormat::Png => Encoder::Png(PngJob::new(
                width,
                height,
                pixels.into_rgba(),
                cli.colors,
                cli.dither.unwrap_or(1.0),
                meta,
            )),
            OutputFormat::Webp => Encoder::Webp(WebpJob::new(width, height, pixels, meta)),
        }
    }

    pub fn encode(&self, quality: u8, effort: Effort) -> Result<Vec<u8>> {
        match self {
            Encoder::Jpeg(job) => job.encode(quality),
            Encoder::Png(job) => job.encode(quality, effort),
            Encoder::Webp(job) => job.encode(quality),
        }
    }

    /// For the only encode of an image: JPEG and lossless PNG free the pixels early
    pub fn encode_once(&mut self, quality: u8) -> Result<Vec<u8>> {
        match self {
            Encoder::Jpeg(job) => job.encode_once(quality),
            Encoder::Png(job) => job.encode_once(quality),
            Encoder::Webp(job) => job.encode(quality),
        }
    }

    pub fn convert(&mut self) -> Result<Vec<u8>> {
        match self {
            Encoder::Jpeg(_) | Encoder::Png(_) => self.encode_once(100),
            Encoder::Webp(job) => job.lossless(),
        }
    }

    pub fn dither(&self, quality: u8) -> Option<f32> {
        match self {
            Encoder::Png(job) if quality < 100 => Some(job.dither()),
            _ => None,
        }
    }

    pub fn drop_dither(&mut self) -> bool {
        match self {
            Encoder::Png(job) if job.dither() > 0.0 => {
                job.disable_dither();
                true
            }
            _ => false,
        }
    }
}

fn is_opaque(rgba: &[u8]) -> bool {
    rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255)
}

fn is_gray<const C: usize>(pixels: &[u8]) -> bool {
    pixels
        .as_chunks::<C>()
        .0
        .iter()
        .all(|p| p[0] == p[1] && p[1] == p[2])
}

/// Bytes 16-19 of an ICC profile name its color space, which has to match the output
fn icc_matches(icc: &[u8], gray: bool) -> bool {
    icc.get(16..20) == Some(if gray { &b"GRAY"[..] } else { &b"RGB "[..] })
}
