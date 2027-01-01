//! Reports single-threaded parser throughput for the files named on stdin, per
//! extension. Every file is read once beforehand so that the disk does not count.
//! Used by bench/README.md.
use std::{
    collections::BTreeMap,
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

use cfind::{config::SupportedLanguage, language::parse_file};

#[derive(Default)]
struct Totals {
    files: usize,
    bytes: usize,
    symbols: usize,
    time: Duration,
    slowest: Duration,
}

fn main() -> anyhow::Result<()> {
    let mut extensions = BTreeMap::<String, Totals>::new();
    for path in io::stdin().lines() {
        let path = path?;
        let path = Path::new(&path);
        let Some(language) = SupportedLanguage::from_path(path) else {
            continue;
        };
        let extension = path.extension().unwrap_or_default().to_string_lossy();
        let bytes = fs::read(path)?.len();
        let start = Instant::now();
        let symbols = parse_file(path, language)?.len();
        let time = start.elapsed();
        let totals = extensions.entry(extension.into_owned()).or_default();
        totals.files += 1;
        totals.bytes += bytes;
        totals.symbols += symbols;
        totals.time += time;
        totals.slowest = totals.slowest.max(time);
    }
    for (extension, totals) in extensions {
        let megabytes = totals.bytes as f64 / 1e6;
        println!(
            "{extension:4} {:7} files {megabytes:8.1} MB {:8} symbols {:9.3} s {:8.1} MB/s, slowest {:.1} ms",
            totals.files,
            totals.symbols,
            totals.time.as_secs_f64(),
            megabytes / totals.time.as_secs_f64(),
            totals.slowest.as_secs_f64() * 1e3,
        );
    }
    Ok(())
}
