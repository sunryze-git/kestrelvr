//! Reports what the `OpenXR` runtime, Vulkan drivers and V4L2 video devices on this machine
//! support. Each section reports why it is unavailable instead of failing the whole run.

mod decode;
mod report;
mod text;
mod v4l2;
mod vulkan;
mod xr;

use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::PathBuf,
};

use anyhow::{Context, Result};
use clap::Parser;

use crate::report::Report;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,

    /// Also decode bundled H.265 and AV1 10-bit clips with the V4L2 hardware
    /// decoder and compare each picture with a software decode.
    #[arg(long)]
    decode: bool,

    /// Write the report to FILE instead of standard output.
    #[arg(long, value_name = "FILE")]
    output: Option<PathBuf>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let mut out: Box<dyn Write> = match &args.output {
        Some(path) => Box::new(BufWriter::new(
            File::create(path).with_context(|| format!("cannot create {}", path.display()))?,
        )),
        None => Box::new(io::stdout().lock()),
    };
    let report = Report::collect(args.decode);
    if args.json {
        serde_json::to_writer_pretty(&mut out, &report)?;
        writeln!(out)?;
    } else {
        text::write(&mut out, &report)?;
    }
    out.flush()?;
    Ok(())
}
