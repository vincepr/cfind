//! Prints every symbol of the files named on stdin, one tab-separated line each, so that two
//! parser implementations can be compared with `diff`. Used by bench/README.md.
use std::{
    io::{self, BufWriter, Write},
    path::Path,
};

use cfind::{config::SupportedLanguage, language::parse_file};
use rayon::prelude::*;

fn main() -> anyhow::Result<()> {
    let paths = io::stdin().lines().collect::<Result<Vec<_>, _>>()?;
    let mut output = BufWriter::new(io::stdout().lock());
    for chunk in paths.chunks(4096) {
        let dumps = chunk
            .par_iter()
            .filter_map(|path| Some((path, SupportedLanguage::from_path(Path::new(path))?)))
            .map(|(path, language)| {
                let symbols = parse_file(Path::new(path), language)?;
                Ok(symbols
                    .iter()
                    .map(|symbol| {
                        format!(
                            "{path}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                            symbol.start_line,
                            symbol.end_line,
                            symbol.kind,
                            symbol.name,
                            symbol.qualified_name,
                            symbol.namespace.as_deref().unwrap_or("-"),
                            symbol.parent.as_deref().unwrap_or("-"),
                        )
                    })
                    .collect::<String>())
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        for dump in dumps {
            output.write_all(dump.as_bytes())?;
        }
    }
    Ok(())
}
