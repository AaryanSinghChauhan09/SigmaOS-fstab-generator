#![forbid(unsafe_code)]
//! SigmaOS-fstab-generator — fstab tool.
//!
//! Commands:
//!   show [FILE]              Parse and print fstab entries
//!   validate [FILE]          Check fsck pass ordering
//!   generate [--root DIR]    Generate entries from mounted filesystems
//!                            (persistent UUID=/LABEL= sources) and write
//!                            to fstab (or --output FILE)
//!   rewrite [FILE] [--root DIR] [--output FILE]
//!                            Rewrite device paths to persistent names
//!
//! Env: SIGMAOS_FSTAB (default /etc/fstab), SIGMAOS_FINDMNT,
//! SIGMAOS_BLKID.

use std::path::PathBuf;
use std::process::ExitCode;

use sigmaos_fstab_generator::{
    read_fstab, render_fstab, rewrite_fstab, validate, FstabGenerator, PersistentNamer,
};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-fstab-generator: {msg}");
    ExitCode::FAILURE
}

const USAGE: &str = "usage: sigmaos-fstab-generator <command>\n\
         \n\
         commands:\n\
         \x20 show [FILE]\n\
         \x20 validate [FILE]\n\
         \x20 generate [--root DIR] [--output FILE]\n\
         \x20 rewrite [FILE] [--root DIR] [--output FILE]";

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn help() -> ! {
    println!("{USAGE}");
    std::process::exit(0);
}

fn fst_path(args: &[String], idx: usize) -> PathBuf {
    args.get(idx)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/fstab"))
}

fn opt_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        help();
    }
    let gen = FstabGenerator::new();
    match args[0].as_str() {
        "show" => {
            let path = fst_path(&args, 1);
            match read_fstab(&path) {
                Ok(es) => {
                    for e in es {
                        println!("{}", e.render());
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "validate" => {
            let path = fst_path(&args, 1);
            match read_fstab(&path).and_then(|es| validate(&es).map(|_| es)) {
                Ok(es) => {
                    println!("{}: {} entries OK", path.display(), es.len());
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "generate" => {
            let root = opt_value(&args, "--root")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/"));
            let out = opt_value(&args, "--output").map(PathBuf::from);
            match gen.generate(&root) {
                Ok(es) => {
                    let text = render_fstab(&es);
                    match out {
                        Some(p) => {
                            if let Some(parent) = p.parent() {
                                if let Err(e) = std::fs::create_dir_all(parent) {
                                    return fail(e);
                                }
                            }
                            match std::fs::write(&p, &text) {
                                Ok(()) => {
                                    println!("wrote {} entries to {}", es.len(), p.display());
                                    ExitCode::SUCCESS
                                }
                                Err(e) => fail(e),
                            }
                        }
                        None => match gen.write(&es) {
                            Ok(()) => {
                                println!(
                                    "wrote {} entries to {}",
                                    es.len(),
                                    gen.fstab_path().display()
                                );
                                ExitCode::SUCCESS
                            }
                            Err(e) => fail(e),
                        },
                    }
                }
                Err(e) => fail(e),
            }
        }
        "rewrite" => {
            let root = opt_value(&args, "--root")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/"));
            let out = opt_value(&args, "--output").map(PathBuf::from);
            let path = fst_path(&args, 1);
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => return fail(e),
            };
            let namer = match PersistentNamer::discover(&root) {
                Ok(n) => n,
                Err(e) => return fail(e),
            };
            match rewrite_fstab(&text, &namer) {
                Ok((new_text, changed)) => {
                    let dest = out.unwrap_or(path);
                    match std::fs::write(&dest, new_text) {
                        Ok(()) => {
                            println!("rewrote {changed} entries -> {}", dest.display());
                            ExitCode::SUCCESS
                        }
                        Err(e) => fail(e),
                    }
                }
                Err(e) => fail(e),
            }
        }
        _ => usage(),
    }
}
