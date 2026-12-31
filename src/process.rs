use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rayon::prelude::*;

use crate::cli::Cli;
use crate::decode::{self, Decoded};
use crate::encode::{Effort, Encoder, OutputFormat};
use crate::plan::{Plan, same_file};
use crate::report::{PNG_JPEG_HINT, Report, Status, human_size};
use crate::search::{Order, Sample, SearchResult, climb, climb_start, fit_size, retest_top};

const DEFAULT_QUALITY: u8 = 75;

/// A search that is not parallel asks for one quality at a time
fn encode_all(encoder: &Encoder, qualities: &[u8], effort: Effort) -> Result<Vec<Vec<u8>>> {
    qualities
        .par_iter()
        .map(|&q| encoder.encode(q, effort))
        .collect()
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub fn process(cli: &Cli, input: &Path, plan: &Plan, report: &mut Report) -> Result<()> {
    let original = fs::read(input).context("cannot read the file")?;
    report.input_bytes = Some(original.len() as u64);
    let mut decoded = decode::decode(&original, cli.inputs.len())?;
    (report.input_width, report.input_height) = (Some(decoded.width), Some(decoded.height));
    let resized = cli
        .max_edge
        .is_some_and(|edge| decoded.shrink_to_edge(edge));
    let Decoded {
        width,
        height,
        pixels,
        mut meta,
    } = decoded;
    (report.width, report.height) = (Some(width), Some(height));

    // The original cannot replace the result if it has metadata to strip
    let mut stripped = false;
    let fields = [&mut meta.icc, &mut meta.exif, &mut meta.xmp];
    for (strip, field) in cli.strips().into_iter().zip(fields) {
        stripped |= strip && field.take().is_some();
    }
    let mut encoder = Encoder::new(plan.format, cli, width, height, pixels, meta);

    let (mut data, mut status) = match cli.max_size {
        None if cli.convert_only => {
            report.tries = 1;
            (encoder.convert()?, Status::Ok)
        }
        None => {
            let quality = cli.quality.unwrap_or(DEFAULT_QUALITY);
            report.quality = Some(quality);
            report.tries = 1;
            (encoder.encode(quality, Effort::Final)?, Status::Ok)
        }
        Some(cap) => {
            let pixels = u64::from(width) * u64::from(height);
            fit_to_cap(cli, plan, &mut encoder, pixels, cap, report)?
        }
    };
    report.dither = report.quality.and_then(|q| encoder.dither(q));

    let kept_original = plan.keeps_format
        && !cli.allow_larger
        && !stripped
        && !resized
        && data.len() >= original.len();
    if kept_original {
        data = original;
        report.quality = None;
        report.dither = None;
        if status == Status::Ok {
            status = Status::KeptOriginal;
        }
    }

    if !(kept_original && same_file(&plan.output, input)) {
        write_atomic(&plan.output, &data)?;
    }
    report.status = status;
    report.format = Some(plan.format);
    report.output = Some(plan.output.display().to_string());
    report.output_bytes = Some(data.len() as u64);
    Ok(())
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn fit_to_cap(
    cli: &Cli,
    plan: &Plan,
    encoder: &mut Encoder,
    pixels: u64,
    cap: u64,
    report: &mut Report,
) -> Result<(Vec<u8>, Status)> {
    let (floor, ceiling) = plan.format.size_mode_bounds();
    let ceiling = cli.quality.unwrap_or(ceiling);
    // An explicit low -q wins over the default floor
    let floor = cli.min_quality.unwrap_or(floor).min(ceiling);
    // Several files or a large image are searched serially to limit memory
    let parallel =
        cli.inputs.len() == 1 && pixels <= 16_000_000 && rayon::current_num_threads() >= 3;
    let is_png = plan.format == OutputFormat::Png;
    let found = if is_png {
        // A PNG within the cap tries lossless alone first, which can save the quantization
        let lossless_first =
            plan.keeps_format && report.input_bytes.is_some_and(|size| size <= cap);
        fit_png(cli, encoder, floor, ceiling, cap, parallel, lossless_first)?
    } else {
        fit_size(floor, ceiling, cap, Order::Interpolate, parallel, |qs| {
            encode_all(encoder, qs, Effort::Final)
        })?
    };
    report.tries = found.tries;
    report.quality = Some(found.quality);
    if found.fits {
        return Ok((found.data, Status::Ok));
    }
    if cli.best_effort {
        return Ok((found.data, Status::BestEffort));
    }

    let bytes = found.data.len() as u64;
    report.status = Status::SizeUnreachable;
    report.dither = encoder.dither(found.quality);
    report.output_bytes = Some(bytes);
    let hint = if is_png {
        PNG_JPEG_HINT
    } else {
        "lower --min-quality"
    };
    bail!(
        "quality {} still takes {}, over the limit of {}; {hint}, or add --best-effort to write the smallest result",
        found.quality,
        human_size(bytes),
        human_size(cap)
    );
}

/// Searches by estimates, which are mostly too large, then finalizes the result and raises it if possible
fn fit_png(
    cli: &Cli,
    encoder: &mut Encoder,
    floor: u8,
    ceiling: u8,
    cap: u64,
    parallel: bool,
    lossless_first: bool,
) -> Result<SearchResult> {
    // q100 is lossless and off the size curve of the lossy qualities
    let hi = ceiling.min(99);
    let order = if ceiling == 100 {
        Order::SplitCeiling {
            parallel: parallel && !lossless_first,
        }
    } else {
        Order::Ceiling
    };
    // If only lossless is allowed, the real size is reported even over the cap
    let effort = if floor == 100 {
        Effort::Final
    } else {
        Effort::Search { cap }
    };
    let mut found = fit_size(floor, ceiling, cap, order, parallel, |qs| {
        encode_all(encoder, qs, effort)
    })?;
    // Dithering noise compresses badly, so search again without it, except for q100, which has none
    if !found.fits && cli.dither.is_none() && hi >= floor && encoder.drop_dither() {
        let first = found;
        found = fit_size(floor, hi, cap, Order::Floor, parallel, |qs| {
            encode_all(encoder, qs, effort)
        })?;
        found.tries += first.tries;
        found.probes = [first.probes, found.probes].concat();
    }

    let quality = found.quality;
    let estimate = found.data.len();
    // Retest 99 under a lossless ceiling, or a lossy ceiling and the quality below it
    let lowest = ceiling.saturating_sub(1);
    let finalize = || encoder.encode(quality, Effort::Final);
    let mut ready = Vec::new();
    if parallel && found.fits && quality < hi {
        let (data, ahead) =
            rayon::join(finalize, || encode_ahead(encoder, quality, hi, lowest, cap));
        (found.data, ready) = (data?, ahead?);
    } else if quality < 100 {
        found.data = finalize()?;
    }
    found.fits = found.data.len() as u64 <= cap;

    let mut retests = 0;
    let from = if found.fits { quality + 1 } else { floor };
    let top = retest_top(
        lowest.max(from)..=hi,
        cap,
        estimate as f64 / found.data.len() as f64,
        &found.probes,
        &mut ready,
        |q| {
            retests += 1;
            encoder.encode(q, Effort::Final)
        },
    )?;
    found.tries += retests;
    if let Some((quality, data)) = top {
        (found.fits, found.quality, found.data) = (true, quality, data);
    } else if found.fits && found.data.len() < estimate {
        // Smaller than estimated, so a higher quality may fit
        let tries = found.tries;
        found = climb(quality, found.data, hi, cap, parallel, ready, |qs| {
            encode_all(encoder, qs, Effort::Final)
        })?;
        found.tries += tries;
    }
    Ok(found)
}

/// What retesting down to `lowest` and climbing from `quality` to `hi` are about to ask for
fn encode_ahead(
    encoder: &Encoder,
    quality: u8,
    hi: u8,
    lowest: u8,
    cap: u64,
) -> Result<Vec<Sample>> {
    let mut ready = Vec::new();
    let ahead = if quality + 3 >= lowest {
        // Near the ceiling, retesting and climbing share these
        climb_start(quality, hi)
    } else {
        // The next quality is usually cached; if it fits, prepare the next jump and midpoint
        let next = quality + 1;
        let data = encoder.encode(next, Effort::Final)?;
        let fits = data.len() as u64 <= cap;
        ready.push((next, data));
        if !fits {
            return Ok(ready);
        }
        vec![quality + 2, quality + 3]
    };
    let encoded = encode_all(encoder, &ahead, Effort::Final)?;
    ready.extend(ahead.into_iter().zip(encoded));
    Ok(ready)
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir)
            .with_context(|| format!("cannot create the directory {}", dir.display()))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".sqz-tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, data).with_context(|| format!("cannot write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
        .with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use clap::Parser;

    use super::*;
    use crate::decode::Pixels;
    use crate::fixtures::{self, sample};
    use crate::meta::Metadata;
    use crate::plan::plan;

    /// Noise, whose size clearly follows the pixel count and quality
    fn noise(format: OutputFormat, width: u32, height: u32, quality: u8) -> Vec<u8> {
        let mut noise = fixtures::noise();
        let rgba = (0..width * height)
            .flat_map(|_| {
                let v = noise();
                [v, v.wrapping_mul(3), 255 - v, 255]
            })
            .collect();
        let cli = Cli::try_parse_from(["sqz", "x"]).unwrap();
        let (pixels, meta) = (Pixels::Rgba(rgba), Metadata::default());
        Encoder::new(format, &cli, width, height, pixels, meta)
            .encode(quality, Effort::Final)
            .unwrap()
    }

    fn run(name: &str, input: &[u8], args: &[&str]) -> (Report, Vec<u8>) {
        let dir = std::env::temp_dir().join(format!("sqz-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("in");
        fs::write(&path, input).unwrap();
        let args = [OsString::from("sqz"), path.clone().into_os_string()]
            .into_iter()
            .chain(args.iter().map(OsString::from));
        let cli = Cli::try_parse_from(args).unwrap();
        let plan = plan(&cli, &path).unwrap();
        let mut report = Report::new(&path);
        let outcome = process(&cli, &path, &plan, &mut report);
        let output = fs::read(&plan.output);
        fs::remove_dir_all(&dir).unwrap();
        outcome.unwrap();
        (report, output.unwrap())
    }

    fn sizes(report: &Report) -> [Option<(u32, u32)>; 2] {
        [
            report.input_width.zip(report.input_height),
            report.width.zip(report.height),
        ]
    }

    #[test]
    fn png_already_within_cap_only_tries_lossless() {
        let input = noise(OutputFormat::Png, 96, 64, 100);
        let (report, output) = run(
            "lossless-first",
            &input,
            &["-s", &input.len().to_string(), "--allow-larger"],
        );
        assert_eq!((report.quality, report.tries), (Some(100), 1));
        assert_eq!(output, input);
    }

    #[test]
    fn max_edge_shrinks_before_fitting_max_size() {
        let input = noise(OutputFormat::Png, 96, 64, 100);
        let (full, _) = run("edge-size", &input, &["-f", "webp", "-s", "3000"]);
        let (report, output) = run(
            "edge-size",
            &input,
            &["-f", "webp", "-s", "3000", "-e", "72"],
        );
        assert_eq!(report.status, Status::Ok);
        assert_eq!(sizes(&report), [Some((96, 64)), Some((72, 48))]);
        assert!(output.len() <= 3000);
        let decoded = decode::decode(&output, 1).unwrap();
        assert_eq!((decoded.width, decoded.height), (72, 48));
        // It still takes a search, but fewer pixels allow a higher quality
        assert!(report.tries > 1);
        assert!(report.quality > full.quality);
    }

    #[test]
    fn sample_images_shrink_and_fit_max_size() {
        // Debug builds decode large images slowly, so run them in parallel
        [
            ("sample.heic", (4000, 3000), (256, 192)),
            ("sample.jpg", (1920, 1280), (256, 171)),
            ("sample.png", (1920, 1280), (256, 171)),
            ("sample.webp", (4275, 2451), (256, 147)),
        ]
        .par_iter()
        .for_each(|&(name, input, output)| {
            let original = fs::read(sample(name)).unwrap();
            let args = ["-e", "256", "-f", "webp", "-s", "10KB"];
            let (report, data) = run(name, &original, &args);
            assert_eq!(report.status, Status::Ok, "{name}");
            assert_eq!(sizes(&report), [Some(input), Some(output)], "{name}");
            assert!(data.len() <= 10_000, "{name}");
            let decoded = decode::decode(&data, 1).unwrap();
            assert_eq!((decoded.width, decoded.height), output, "{name}");
            // Only the HEIC sample has EXIF, which must reach the output
            assert_eq!(decoded.meta.exif.is_some(), name == "sample.heic", "{name}");
        });
    }

    #[test]
    fn resized_output_never_falls_back_to_the_original() {
        let input = noise(OutputFormat::Jpeg, 64, 48, 1);
        // Not scaled, so the original replaces a result that is not smaller
        for args in [&["-q", "100"][..], &["-q", "100", "-e", "64"]] {
            let (report, output) = run("edge-original", &input, args);
            assert_eq!(report.status, Status::KeptOriginal);
            assert_eq!(sizes(&report), [Some((64, 48)); 2]);
            assert_eq!(output, input);
        }

        let (report, output) = run("edge-original", &input, &["-q", "100", "-e", "60"]);
        assert!(output.len() >= input.len());
        assert_eq!(report.status, Status::Ok);
        assert_eq!(sizes(&report), [Some((64, 48)), Some((60, 45))]);
        let decoded = decode::decode(&output, 1).unwrap();
        assert_eq!((decoded.width, decoded.height), (60, 45));
    }
}
