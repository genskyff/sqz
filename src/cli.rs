use std::path::PathBuf;

use clap::{Parser, ValueEnum};

/// Compress PNG, JPEG, HEIC and WebP images
///
/// Compresses at -q 75 by default; with -s, finds the highest quality that fits the size
///
/// The output keeps the input format by default, except that HEIC becomes JPEG
#[derive(Debug, Parser)]
#[command(name = "sqz", version)]
pub struct Cli {
    /// Input files, with * and ? as wildcards
    #[arg(required = true)]
    pub inputs: Vec<PathBuf>,

    /// Output file, for a single input; its extension sets the format unless -f is given
    #[arg(short, long, conflicts_with = "out_dir")]
    pub output: Option<PathBuf>,

    /// Output directory, by default that of the input file
    #[arg(short = 'd', long)]
    pub out_dir: Option<PathBuf>,

    /// Suffix for output file names, default .min, or none with -d
    #[arg(long)]
    pub suffix: Option<String>,

    /// Output format
    #[arg(short, long, value_enum, ignore_case = true, default_value_t = FormatArg::Auto)]
    pub format: FormatArg,

    /// Convert without reducing quality: PNG and WebP lossless, JPEG at q100; needs a format from -f or the extension of -o
    #[arg(short, long, conflicts_with_all = ["quality", "max_size", "min_quality", "best_effort", "colors", "dither"])]
    pub convert_only: bool,

    /// Maximum long edge in pixels, after EXIF rotation; larger images are scaled down, smaller ones left alone
    #[arg(short = 'e', long, value_parser = clap::value_parser!(u32).range(1..))]
    pub max_edge: Option<u32>,

    /// Quality 0-100, default 75, where 100 is lossless for PNG; with -s it is the upper limit, default 95 for JPEG/WebP and 100 for PNG
    #[arg(short, long, value_parser = clap::value_parser!(u8).range(0..=100))]
    pub quality: Option<u8>,

    /// Maximum output size, such as 500KB, 1.5MB or 300KiB; KB=1000, KiB=1024
    #[arg(short = 's', long, value_parser = parse_size)]
    pub max_size: Option<u64>,

    /// Lowest quality for the -s search, default 1 for JPEG/WebP and 30 for PNG, whose colors degrade badly below that
    #[arg(short = 'Q', long, value_parser = clap::value_parser!(u8).range(0..=100))]
    pub min_quality: Option<u8>,

    /// Write the smallest result when -s cannot be met, instead of failing without output
    #[arg(short, long)]
    pub best_effort: bool,

    /// JPEG chroma subsampling
    #[arg(long, value_enum, default_value_t = Chroma::C420)]
    pub chroma: Chroma,

    /// Background for transparent images converted to JPEG, in hex RGB
    #[arg(long, default_value = "ffffff", value_parser = parse_color)]
    pub background: [u8; 3],

    /// Maximum number of colors for lossy PNG, 2-256
    #[arg(long, default_value_t = 256, value_parser = clap::value_parser!(u32).range(2..=256))]
    pub colors: u32,

    /// Dithering strength for lossy PNG, 0-1, default 1; if not given, -s retries without dithering when it cannot be met
    #[arg(long, value_parser = parse_unit)]
    pub dither: Option<f32>,

    /// Drop ICC, EXIF and XMP
    #[arg(short = 'x', long)]
    pub strip_all: bool,

    /// Drop ICC
    #[arg(long)]
    pub strip_icc: bool,

    /// Drop EXIF
    #[arg(long)]
    pub strip_exif: bool,

    /// Drop XMP
    #[arg(long)]
    pub strip_xmp: bool,

    /// Write a same-format result even if it is not smaller, instead of copying the original
    #[arg(long)]
    pub allow_larger: bool,

    /// Overwrite existing output files, including the input file itself
    #[arg(short = 'y', long)]
    pub overwrite: bool,

    /// Number of threads, by default one per logical CPU
    #[arg(short, long)]
    pub jobs: Option<usize>,

    /// Print the results as JSON
    #[arg(long)]
    pub json: bool,
}

impl Cli {
    /// In the order ICC, EXIF, XMP
    pub fn strips(&self) -> [bool; 3] {
        [self.strip_icc, self.strip_exif, self.strip_xmp].map(|strip| strip || self.strip_all)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FormatArg {
    Auto,
    #[value(alias = "jpg")]
    Jpeg,
    Png,
    Webp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Chroma {
    /// 4:2:0, smaller, for photos
    #[value(name = "420")]
    C420,
    /// 4:4:4, full chroma, for text and line art
    #[value(name = "444")]
    C444,
}

fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let value: f64 = num.parse().map_err(|_| format!("invalid size: {s}"))?;
    let unit_bytes: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1e3,
        "m" | "mb" => 1e6,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        other => {
            return Err(format!(
                "unknown unit {other:?}, expected B, KB, MB, KiB or MiB"
            ));
        }
    };
    let bytes = (value * unit_bytes).floor();
    if bytes < 1.0 {
        return Err("the size must be at least 1 byte".into());
    }
    Ok(bytes as u64)
}

fn parse_color(s: &str) -> Result<[u8; 3], String> {
    let hex = s.trim().trim_start_matches('#');
    match u32::from_str_radix(hex, 16).map(u32::to_be_bytes) {
        Ok([_, r, g, b]) if hex.len() == 6 => Ok([r, g, b]),
        _ => Err(format!(
            "invalid color {s:?}, expected 6 hex digits such as ffffff"
        )),
    }
}

fn parse_unit(s: &str) -> Result<f32, String> {
    let v: f32 = s.parse().map_err(|_| format!("invalid number: {s}"))?;
    if (0.0..=1.0).contains(&v) {
        Ok(v)
    } else {
        Err("must be between 0 and 1".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(["sqz", "a.png"].iter().chain(args))
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("500KB"), Ok(500_000));
        assert_eq!(parse_size("1.5mb"), Ok(1_500_000));
        assert_eq!(parse_size("300KiB"), Ok(307_200));
        assert_eq!(parse_size("2048"), Ok(2048));
        assert_eq!(parse_size(" 2 M "), Ok(2_000_000));
        assert!(parse_size("abc").is_err());
        assert!(parse_size("10GB").is_err());
        assert!(parse_size("0").is_err());
    }

    #[test]
    fn colors() {
        assert_eq!(parse_color("#FF8000"), Ok([255, 128, 0]));
        for color in ["fff", "ff80000", "gg8000", "aé1bc"] {
            assert!(parse_color(color).is_err(), "{color}");
        }
    }

    #[test]
    fn format_names() {
        let format = |name: &str| parse(&["-f", name]).map(|c| c.format);
        for name in ["jpeg", "jpg", "JPG", "Jpeg"] {
            assert_eq!(format(name).unwrap(), FormatArg::Jpeg, "{name}");
        }
        assert_eq!(format("webp").unwrap(), FormatArg::Webp);
        assert!(format("gif").is_err());
    }

    #[test]
    fn max_edge_takes_a_positive_integer() {
        let max_edge = |args: &[&str]| parse(args).map(|c| c.max_edge);
        assert_eq!(max_edge(&[]).unwrap(), None);
        assert_eq!(max_edge(&["-e", "1600"]).unwrap(), Some(1600));
        assert_eq!(max_edge(&["--max-edge", "1"]).unwrap(), Some(1));
        for arg in [
            "--max-edge=0",
            "--max-edge=-1",
            "--max-edge=1.5",
            "--max-edge=abc",
            "--max-edge=",
        ] {
            assert!(max_edge(&[arg]).is_err(), "{arg}");
        }
        assert!(max_edge(&["-e", "-1"]).is_err());
    }

    #[test]
    fn convert_only_rejects_quality_options() {
        let convert = |extra: &[&str]| parse(&[&["-f", "webp", "--convert-only"], extra].concat());
        assert!(convert(&[]).is_ok());
        assert!(convert(&["--chroma", "444"]).is_ok());
        for extra in [
            &["-q", "80"][..],
            &["-s", "100KB"],
            &["--min-quality", "10"],
            &["--best-effort"],
            &["--colors", "64"],
            &["--dither", "0"],
        ] {
            assert!(convert(extra).is_err(), "{extra:?}");
        }
    }

    #[test]
    fn strip_all_covers_every_kind() {
        let strips = |args: &[&str]| parse(args).unwrap().strips();
        assert_eq!(strips(&[]), [false; 3]);
        assert_eq!(strips(&["--strip-all"]), [true; 3]);
        assert_eq!(strips(&["--strip-exif"]), [false, true, false]);
    }
}
