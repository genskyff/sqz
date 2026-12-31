use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rayon::prelude::*;

use crate::cli::Cli;
use crate::decode::{self, InputFormat};
use crate::encode::{Effort, Encoder, OutputFormat};
use crate::meta::Metadata;
use crate::plan::{Plan, same_file};
use crate::report::{PNG_JPEG_HINT, Report, Status, human_size};
use crate::search::{Fit, Order, climb, climb_start, fit_size, retest_top};

const DEFAULT_QUALITY: u8 = 75;

fn encode_all(
    encoder: &Encoder,
    qualities: &[u8],
    effort: Effort,
    parallel: bool,
) -> Result<Vec<Vec<u8>>> {
    let encode = |&q: &u8| encoder.encode(q, effort);
    if parallel {
        qualities.par_iter().map(encode).collect()
    } else {
        qualities.iter().map(encode).collect()
    }
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub fn process(cli: &Cli, input: &Path, plan: &Plan, report: &mut Report) -> Result<()> {
    let original = fs::read(input).context("cannot read the file")?;
    report.input_bytes = Some(original.len() as u64);
    let mut decoded = decode::decode(&original, cli.inputs.len())?;
    (report.input_width, report.input_height) = (Some(decoded.width), Some(decoded.height));
    let resized = cli
        .max_edge
        .is_some_and(|edge| decoded.shrink_to_edge(edge).is_some());
    let (width, height) = (decoded.width, decoded.height);
    (report.width, report.height) = (Some(width), Some(height));

    // The original cannot replace the result if it has metadata to strip
    let (strip_icc, strip_exif, strip_xmp) = cli.strips();
    let strips_metadata = (strip_icc && decoded.icc.is_some())
        || (strip_exif && decoded.exif.is_some())
        || (strip_xmp && decoded.xmp.is_some());
    let meta = Metadata {
        icc: decoded.icc.as_deref().filter(|_| !strip_icc),
        exif: decoded.exif.as_deref().filter(|_| !strip_exif),
        xmp: decoded.xmp.as_deref().filter(|_| !strip_xmp),
    };
    let mut encoder = Encoder::new(plan.format, cli, width, height, decoded.pixels, meta);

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
    if report.quality.is_some_and(|q| q < 100) {
        report.dither = encoder.dither();
    }

    let kept_original = plan.format.same_as(plan.input_format)
        && !cli.allow_larger
        && !strips_metadata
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
    let format = plan.format;
    let ceiling = cli.quality.unwrap_or(format.size_mode_ceiling());
    // An explicit low -q wins over the default floor
    let min_quality = cli
        .min_quality
        .unwrap_or(format.size_mode_floor())
        .min(ceiling);
    let is_png = matches!(format, OutputFormat::Png);
    // PNG q100 is lossless and off the size curve of the lossy qualities
    let split = is_png && ceiling >= 100;
    // Several files or a large image are searched serially to limit memory
    let parallel =
        cli.inputs.len() == 1 && pixels <= 16_000_000 && rayon::current_num_threads() >= 3;
    // If only lossless is allowed, the real size is reported even over the cap
    let probe = if split && min_quality == 100 {
        Effort::Final
    } else {
        Effort::Search { cap }
    };
    let order = if !is_png {
        Order::Interpolate
    } else if split {
        // A PNG within the cap tries lossless alone first, which can save the quantization
        let loose = plan.input_format == InputFormat::Png
            && report.input_bytes.is_some_and(|size| size <= cap);
        Order::SplitCeiling {
            parallel: parallel && !loose,
        }
    } else {
        Order::Ceiling
    };
    let mut search_ceiling = ceiling;
    let mut result = fit_size(min_quality, ceiling, cap, order, parallel, |qs| {
        encode_all(encoder, qs, probe, parallel)
    })?;
    let mut probes = std::mem::take(&mut result.probes);
    // Dithering noise compresses badly, so search again without it, up to 99 as 100 never dithers
    let ditherless_ceiling = ceiling.min(99);
    if matches!(result.fit, Fit::Unreachable { .. })
        && cli.dither.is_none()
        && ditherless_ceiling >= min_quality
        && encoder.drop_dither()
    {
        let retry = fit_size(
            min_quality,
            ditherless_ceiling,
            cap,
            Order::Floor,
            parallel,
            |qs| encode_all(encoder, qs, probe, parallel),
        )?;
        result.tries += retry.tries;
        result.fit = retry.fit;
        probes.extend(retry.probes);
        search_ceiling = ditherless_ceiling;
    }
    report.tries = result.tries;
    let found = matches!(result.fit, Fit::Found { .. });
    let (Fit::Found {
        mut quality,
        data: searched,
    }
    | Fit::Unreachable {
        mut quality,
        data: searched,
    }) = result.fit;
    // The search overestimates, so the final size decides
    let searched_len = searched.len();
    let hi = search_ceiling.min(99);
    // After lossless only 99 is retested, otherwise a lossy ceiling and the quality below it
    let lowest = if split { 99 } else { ceiling.saturating_sub(1) };
    let refine = || encoder.refine(quality, searched);
    let (mut data, mut ready) = if parallel && is_png && found && quality < hi {
        let prepare = || -> Result<Vec<_>> {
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
            let batch = encode_all(encoder, &ahead, Effort::Final, true)?;
            ready.extend(ahead.into_iter().zip(batch));
            Ok(ready)
        };
        let (data, batch) = rayon::join(refine, prepare);
        (data?, batch?)
    } else {
        (refine()?, Vec::new())
    };
    let mut fits = data.len() as u64 <= cap;
    // JPEG and WebP sizes were final all along
    let mut top = None;
    if is_png {
        let candidates = lowest.max(min_quality)..=ceiling.min(99);
        let gap = searched_len as f64 / data.len() as f64;
        let mut retests = 0;
        top = retest_top(
            candidates,
            fits.then_some(quality),
            cap,
            gap,
            &probes,
            &mut ready,
            |q| {
                retests += 1;
                encoder.encode(q, Effort::Final)
            },
        )?;
        report.tries += retests;
    }
    match top {
        Some((q, d)) => {
            (quality, data) = (q, d);
            fits = true;
        }
        // Smaller than estimated, so a higher quality may fit
        None if fits && data.len() < searched_len => {
            let (q, d, tries) = climb(quality, data, hi, cap, parallel, ready, |qs| {
                encode_all(encoder, qs, Effort::Final, parallel)
            })?;
            (quality, data) = (q, d);
            report.tries += tries;
        }
        None => {}
    }
    let status = if fits {
        Status::Ok
    } else if cli.best_effort {
        Status::BestEffort
    } else {
        report.status = Status::SizeUnreachable;
        report.quality = Some(quality);
        report.dither = encoder.dither().filter(|_| quality < 100);
        report.output_bytes = Some(data.len() as u64);
        let hint = if is_png {
            PNG_JPEG_HINT
        } else {
            "lower --min-quality"
        };
        bail!(
            "quality {quality} still takes {}, over the limit of {}; {hint}, or add --best-effort to write the smallest result",
            human_size(data.len() as u64),
            human_size(cap)
        );
    };
    report.quality = Some(quality);
    Ok((data, status))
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
    use crate::plan::plan;

    /// Noise, whose size clearly follows the pixel count and quality
    fn noise(format: OutputFormat, width: u32, height: u32, quality: u8) -> Vec<u8> {
        let mut state = 5u32;
        let rgba = (0..width * height)
            .flat_map(|_| {
                state = state.wrapping_mul(1103515245).wrapping_add(12345) & 0x7fff_ffff;
                let v = (state >> 16) as u8;
                [v, v.wrapping_mul(3), 255 - v, 255]
            })
            .collect();
        let cli = Cli::try_parse_from(["sqz", "x"]).unwrap();
        Encoder::new(
            format,
            &cli,
            width,
            height,
            decode::Pixels::Rgba(rgba),
            Metadata::default(),
        )
        .encode(quality, Effort::Final)
        .unwrap()
    }

    /// Processes `input` in a temporary directory and returns the report and the file written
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

    /// The reported sizes before and after scaling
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
            let original = fs::read(decode::sample(name)).unwrap();
            let args = ["-e", "256", "-f", "webp", "-s", "10KB"];
            let (report, data) = run(name, &original, &args);
            assert_eq!(report.status, Status::Ok, "{name}");
            assert_eq!(sizes(&report), [Some(input), Some(output)], "{name}");
            assert!(data.len() <= 10_000, "{name}");
            let decoded = decode::decode(&data, 1).unwrap();
            assert_eq!((decoded.width, decoded.height), output, "{name}");
            // Only the HEIC sample has EXIF, which must reach the output
            assert_eq!(decoded.exif.is_some(), name == "sample.heic", "{name}");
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
