mod jpeg;
mod png;
mod webp;

use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::cli::Cli;
use crate::decode::{InputFormat, Pixels};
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

    pub fn same_as(self, input: InputFormat) -> bool {
        matches!(
            (self, input),
            (OutputFormat::Jpeg, InputFormat::Jpeg)
                | (OutputFormat::Png, InputFormat::Png)
                | (OutputFormat::Webp, InputFormat::Webp)
        )
    }

    /// Above 95, lossy formats grow sharply without a visible gain
    pub fn size_mode_ceiling(self) -> u8 {
        match self {
            OutputFormat::Jpeg | OutputFormat::Webp => 95,
            OutputFormat::Png => 100,
        }
    }

    pub fn size_mode_floor(self) -> u8 {
        match self {
            OutputFormat::Jpeg | OutputFormat::Webp => 1,
            OutputFormat::Png => 30,
        }
    }
}

pub enum Encoder<'a> {
    Jpeg(JpegJob<'a>),
    Png(PngJob<'a>),
    Webp(WebpJob<'a>),
}

#[cfg_attr(feature = "hotpath", hotpath::measure_all)]
impl<'a> Encoder<'a> {
    pub fn new(
        format: OutputFormat,
        cli: &Cli,
        width: u32,
        height: u32,
        pixels: Pixels,
        meta: Metadata<'a>,
    ) -> Self {
        match format {
            OutputFormat::Jpeg => Encoder::Jpeg(JpegJob::new(
                width,
                height,
                pixels,
                cli.chroma,
                cli.background,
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

    pub fn convert(&self) -> Result<Vec<u8>> {
        match self {
            Encoder::Jpeg(job) => job.encode(100),
            Encoder::Png(job) => job.encode(100, Effort::Final),
            Encoder::Webp(job) => job.lossless(),
        }
    }

    pub fn refine(&self, quality: u8, searched: Vec<u8>) -> Result<Vec<u8>> {
        match self {
            Encoder::Png(job) if quality < 100 => job.refine(quality, searched),
            _ => Ok(searched),
        }
    }

    pub fn dither(&self) -> Option<f32> {
        match self {
            Encoder::Jpeg(_) | Encoder::Webp(_) => None,
            Encoder::Png(job) => Some(job.dither()),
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
