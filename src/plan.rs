use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::cli::{Cli, FormatArg};
use crate::decode::{self, InputFormat};
use crate::encode::OutputFormat;

pub struct Plan {
    pub format: OutputFormat,
    pub keeps_format: bool,
    pub output: PathBuf,
}

/// PowerShell and cmd leave wildcards to us; those without a match stay and are reported later
pub fn expand_inputs(inputs: &[PathBuf]) -> Vec<PathBuf> {
    let options = glob::MatchOptions {
        case_sensitive: !cfg!(windows),
        ..Default::default()
    };
    let mut seen = HashSet::new();
    let mut expanded = Vec::new();
    for input in inputs {
        let matches: Vec<PathBuf> = if is_pattern(input) {
            glob::glob_with(&input.to_string_lossy(), options)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|p| p.is_file())
                .collect()
        } else {
            vec![input.clone()]
        };
        if matches.is_empty() {
            expanded.push(input.clone());
        }
        expanded.extend(matches.into_iter().filter(|p| seen.insert(path_key(p))));
    }
    expanded
}

/// Wildcard characters are allowed in file names outside Windows
fn is_pattern(path: &Path) -> bool {
    path.to_string_lossy().contains(['*', '?']) && !path.exists()
}

pub fn plan(cli: &Cli, input: &Path) -> Result<Plan> {
    if is_pattern(input) {
        bail!("no files match the pattern");
    }
    let mut head = Vec::with_capacity(512);
    File::open(input)
        .context("cannot open the file")?
        .take(512)
        .read_to_end(&mut head)
        .context("cannot read the file")?;
    let input_format = decode::sniff(&head).context(decode::UNSUPPORTED_INPUT)?;

    let default = match input_format {
        InputFormat::Png => OutputFormat::Png,
        InputFormat::Jpeg | InputFormat::Heic => OutputFormat::Jpeg,
        InputFormat::Webp => OutputFormat::Webp,
    };
    let format = explicit_format(cli).unwrap_or(default);

    let output = output_path(cli, input, format);
    if !cli.overwrite && output.exists() {
        if same_file(&output, input) {
            bail!("the output is the input file; add --overwrite to replace it");
        }
        bail!(
            "the output file already exists: {}; add --overwrite to replace it",
            output.display()
        );
    }
    Ok(Plan {
        format,
        keeps_format: format == default && input_format != InputFormat::Heic,
        output,
    })
}

pub fn explicit_format(cli: &Cli) -> Option<OutputFormat> {
    match cli.format {
        FormatArg::Jpeg => Some(OutputFormat::Jpeg),
        FormatArg::Png => Some(OutputFormat::Png),
        FormatArg::Webp => Some(OutputFormat::Webp),
        FormatArg::Auto => cli.output.as_deref().and_then(OutputFormat::from_path),
    }
}

fn output_path(cli: &Cli, input: &Path, format: OutputFormat) -> PathBuf {
    if let Some(output) = &cli.output {
        return output.clone();
    }
    let dir = cli
        .out_dir
        .as_deref()
        .or_else(|| input.parent())
        .unwrap_or(Path::new(""));
    let suffix = cli
        .suffix
        .as_deref()
        .unwrap_or(if cli.out_dir.is_some() { "" } else { ".min" });
    let stem = input.file_stem().unwrap_or_default().to_string_lossy();
    let ext = match input.extension() {
        Some(ext) if OutputFormat::from_path(input) == Some(format) => ext.to_string_lossy(),
        _ => format.extension().into(),
    };
    dir.join(format!("{stem}{suffix}.{ext}"))
}

pub fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Identifies a file by its absolute path, as an output may not exist yet
pub fn path_key(path: &Path) -> String {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let key = abs.to_string_lossy().into_owned();
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::fixtures::sample;

    #[test]
    fn expand_inputs_globs_and_dedupes() {
        let dir = std::env::temp_dir().join(format!("sqz-glob-{}", std::process::id()));
        // A directory named like an image must not match
        fs::create_dir_all(dir.join("sub.png")).unwrap();
        for name in ["a.png", "b.PNG", "c.jpg"] {
            fs::write(dir.join(name), b"").unwrap();
        }
        let literal = dir.join("a.png");
        let missing = dir.join("*.webp");
        let got = expand_inputs(&[
            literal.clone(),
            dir.join("*.png"),
            missing.clone(),
            dir.join("c.jpg"),
        ]);
        fs::remove_dir_all(&dir).unwrap();

        let mut expected = vec![literal];
        if cfg!(windows) {
            expected.push(dir.join("b.PNG"));
        }
        expected.extend([missing, dir.join("c.jpg")]);
        assert_eq!(got, expected);
    }

    #[test]
    fn plans_sample_images() {
        for (name, format, output) in [
            ("sample.heic", OutputFormat::Jpeg, "sample.jpg"),
            ("sample.jpeg", OutputFormat::Jpeg, "sample.jpeg"),
            ("sample.jpg", OutputFormat::Jpeg, "sample.jpg"),
            ("sample.png", OutputFormat::Png, "sample.png"),
            ("sample.webp", OutputFormat::Webp, "sample.webp"),
        ] {
            let cli = Cli::try_parse_from(["sqz", "a", "-d", "out", "-y"]).unwrap();
            let plan = plan(&cli, &sample(name)).unwrap();
            assert_eq!(plan.format, format, "{name}");
            assert_eq!(plan.output, Path::new("out").join(output), "{name}");
        }
    }

    #[test]
    fn explicit_format_prefers_flag_over_extension() {
        let explicit = |args: &[&str]| {
            explicit_format(&Cli::try_parse_from(["sqz", "a"].iter().chain(args)).unwrap())
        };
        assert_eq!(explicit(&[]), None);
        assert_eq!(explicit(&["-o", "x.gif"]), None);
        assert_eq!(explicit(&["-o", "x.JPEG"]), Some(OutputFormat::Jpeg));
        assert_eq!(
            explicit(&["-f", "png", "-o", "x.webp"]),
            Some(OutputFormat::Png)
        );
    }
}
