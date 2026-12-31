mod cli;
mod decode;
mod encode;
#[cfg(test)]
mod fixtures;
mod meta;
mod plan;
mod process;
mod report;
mod search;

use std::collections::HashMap;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Result, anyhow, bail};
use clap::Parser;
use rayon::prelude::*;

use cli::Cli;
use plan::{expand_inputs, explicit_format, path_key, plan};
use process::process;
use report::{Report, print_human, print_json};

#[cfg_attr(feature = "hotpath", hotpath::main)]
fn main() -> ExitCode {
    let mut cli = Cli::parse();
    cli.inputs = expand_inputs(&cli.inputs);
    match run(&cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

/// Returns whether every input succeeded, or an error for invalid arguments
fn run(cli: &Cli) -> Result<bool> {
    if cli.output.is_some() && cli.inputs.len() > 1 {
        bail!("-o takes a single input; use -d for several");
    }
    if cli.convert_only && explicit_format(cli).is_none() {
        bail!("--convert-only needs a format from -f or the extension of -o");
    }
    if let Some(threads) = cli.jobs {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global()
            .map_err(|e| anyhow!("cannot create the thread pool: {e}"))?;
    }

    let plans: Vec<_> = cli
        .inputs
        .iter()
        .map(|input| (input, plan(cli, input)))
        .collect();

    let mut claimed = HashMap::new();
    for (input, plan) in &plans {
        if let Ok(plan) = plan
            && let Some(other) = claimed.insert(path_key(&plan.output), input)
        {
            bail!(
                "{} and {} would both be written to {}; use separate runs with a different -d or --suffix",
                other.display(),
                input.display(),
                plan.output.display()
            );
        }
    }

    let reports: Vec<_> = plans
        .into_par_iter()
        .map(|(input, plan)| {
            let start = Instant::now();
            let mut report = Report::new(input);
            if let Err(e) = plan.and_then(|plan| process(cli, input, &plan, &mut report)) {
                report.error = Some(format!("{e:#}"));
            }
            report.elapsed_ms = start.elapsed().as_millis() as u64;
            report
        })
        .collect();

    if cli.json {
        print_json(&reports);
    } else {
        print_human(&reports);
    }
    Ok(!reports.iter().any(Report::failed))
}
