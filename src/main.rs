// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! SigmaOS-cups-filters — CLI over the real CUPS filter engine.
//!
//! Commands:
//!   filters                  list /usr/lib/cups/filter binaries
//!   types [grep]             list MIME types + detection rules
//!   convs                    list conversion rules
//!   path <src> <dst>         resolve filter chain between MIME types
//!   models [grep]            lpinfo -m PPD/model list
//!   convert <file> [opts]    run cupsfilter (-i/-m/-d/-n, --out FILE)
//!
//! Options for convert: --in-mime T --out-mime T --printer P --copies N --out FILE --timeout SECS

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use cups_filters::{
    cupsfilter_run, filter_dir, filter_inventory, find_path, load_convs, load_types, mime_dir,
    models, FilterOpts,
};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-cups-filters: {msg}");
    ExitCode::from(1)
}

fn usage() -> ExitCode {
    eprintln!("usage: sigmaos-cups-filters <filters|types|convs|path|models|convert> ...");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        return usage();
    };
    match cmd.as_str() {
        "filters" => match filter_inventory(&filter_dir()) {
            Ok(names) => {
                for n in names {
                    println!("{n}");
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(format!("cannot list {}: {e}", filter_dir().display())),
        },
        "types" => {
            let grep = args.get(1).cloned().unwrap_or_default();
            match load_types(&mime_dir()) {
                Ok(types) => {
                    let mut n = 0;
                    for t in types {
                        if !grep.is_empty() && !t.mime.contains(&grep) {
                            continue;
                        }
                        n += 1;
                        println!("{}\t{}", t.mime, t.rules.join(" "));
                    }
                    eprintln!("({n} types)");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(format!("cannot load types: {e}")),
            }
        }
        "convs" => match load_convs(&mime_dir()) {
            Ok(rules) => {
                for r in rules {
                    println!(
                        "{} -> {} cost={} filters=[{}] ({})",
                        r.src,
                        r.dst,
                        r.cost,
                        r.filters.join(","),
                        r.origin
                    );
                }
                ExitCode::SUCCESS
            }
            Err(e) => fail(format!("cannot load convs: {e}")),
        },
        "path" => {
            let (Some(src), Some(dst)) = (args.get(1), args.get(2)) else {
                return usage();
            };
            match load_convs(&mime_dir()) {
                Ok(rules) => match find_path(&rules, src, dst) {
                    Some(path) => {
                        if path.is_empty() {
                            println!("{src} == {dst} (no conversion needed)");
                        } else {
                            for (i, r) in path.iter().enumerate() {
                                println!(
                                    "{}: {} -> {} cost={} filters=[{}]",
                                    i + 1,
                                    r.src,
                                    r.dst,
                                    r.cost,
                                    if r.filters.is_empty() {
                                        "-".into()
                                    } else {
                                        r.filters.join(",")
                                    }
                                );
                            }
                        }
                        ExitCode::SUCCESS
                    }
                    None => fail(format!("no conversion path {src} -> {dst}")),
                },
                Err(e) => fail(format!("cannot load convs: {e}")),
            }
        }
        "models" => {
            let grep = args.get(1).cloned().unwrap_or_default();
            match models() {
                Ok(ms) => {
                    let mut n = 0;
                    for m in ms {
                        if !grep.is_empty()
                            && !m.name.to_lowercase().contains(&grep.to_lowercase())
                            && !m.ppd_uri.contains(&grep)
                        {
                            continue;
                        }
                        n += 1;
                        println!("{}\t{}\t{}", m.name, m.driver, m.ppd_uri);
                    }
                    eprintln!("({n} models)");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(format!("lpinfo -m failed: {e}")),
            }
        }
        "convert" => {
            let Some(file) = args.get(1) else {
                return usage();
            };
            let mut opts = FilterOpts::default();
            let mut out_path: Option<PathBuf> = None;
            let mut timeout = Duration::from_secs(120);
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--in-mime" => {
                        opts.input_mime = args.get(i + 1).cloned();
                        i += 2;
                    }
                    "--out-mime" => {
                        opts.output_mime = args.get(i + 1).cloned();
                        i += 2;
                    }
                    "--printer" => {
                        opts.printer = args.get(i + 1).cloned();
                        i += 2;
                    }
                    "--copies" => {
                        opts.copies = args.get(i + 1).and_then(|s| s.parse().ok());
                        i += 2;
                    }
                    "--out" => {
                        out_path = args.get(i + 1).map(PathBuf::from);
                        i += 2;
                    }
                    "--timeout" => {
                        timeout = Duration::from_secs(
                            args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(120),
                        );
                        i += 2;
                    }
                    other => return fail(format!("unknown option: {other}")),
                }
            }
            match cupsfilter_run(std::path::Path::new(file), &opts, timeout) {
                Ok((data, stderr)) => {
                    if let Some(p) = out_path {
                        if let Err(e) = std::fs::write(&p, &data) {
                            return fail(format!("cannot write {}: {e}", p.display()));
                        }
                        eprintln!("wrote {} bytes -> {}", data.len(), p.display());
                    } else {
                        use std::io::Write;
                        let _ = std::io::stdout().write_all(&data);
                    }
                    if !stderr.trim().is_empty() {
                        eprintln!("cupsfilter: {}", stderr.trim());
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(format!("cupsfilter failed: {e}")),
            }
        }
        _ => usage(),
    }
}
