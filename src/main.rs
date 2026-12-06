//! SigmaOS-fstab-generator — CLI over the persistent generator store.
//!
//! Commands:
//!   generator add <id> <name> [kind] [detail]
//!   generator list
//!   event add <id> <subject> [detail] [timestamp]
//!   event list
//!   stats
//!
//! Store location: `--store PATH`, `$SIGMAOS_FSTAB_GENERATOR_STORE`, else
//! `$XDG_STATE_HOME/sigmaos/fstab-generator.db`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use sigmaos_fstab_generator::{
    rewrite_fstab, ArchFstabGenerator, Event, Generator, PersistentNamer,
};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-fstab-generator: {msg}");
    ExitCode::FAILURE
}

fn usage() -> ! {
    eprintln!(
        "usage: sigmaos-fstab-generator [--store PATH] <command>\n\
         \n\
         commands:\n\
         \x20 generator add <id> <name> [kind] [detail]\n\
         \x20 generator list\n\
         \x20 event add <id> <subject> [detail] [timestamp]\n\
         \x20 event list\n\
         \x20 stats\n\
         \x20 generate <fstab> [--root DIR] [--output FILE]   rewrite to UUID=/LABEL= etc."
    );
    std::process::exit(2);
}

fn store_path(args: &[String]) -> Result<(PathBuf, Vec<String>), ExitCode> {
    let mut path = std::env::var("SIGMAOS_FSTAB_GENERATOR_STORE")
        .map(PathBuf::from)
        .ok()
        .or_else(|| {
            std::env::var("XDG_STATE_HOME")
                .ok()
                .map(|d| PathBuf::from(d).join("sigmaos/fstab-generator.db"))
        })
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".local/state/sigmaos/fstab-generator.db"))
        })
        .unwrap_or_else(|| PathBuf::from("fstab-generator.db"));
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--store" {
            match it.next() {
                Some(p) => path = PathBuf::from(p),
                None => return Err(fail("--store requires a path")),
            }
        } else {
            rest.push(a.clone());
        }
    }
    Ok((path, rest))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        usage();
    }
    let (path, rest) = match store_path(&args) {
        Ok(v) => v,
        Err(code) => return code,
    };
    // generate rewrites fstab files; doesn't touch the store.
    if rest.first().map(String::as_str) == Some("generate") {
        return generate_cmd(&rest[1..]);
    }
    let mut store = match ArchFstabGenerator::load_from(&path) {
        Ok(s) => s,
        Err(e) => return fail(format!("cannot load {}: {e}", path.display())),
    };
    let (cmd, rest) = match rest.split_first() {
        Some((c, sub)) => (c.as_str(), sub),
        None => usage(),
    };

    let mut dirty = false;
    match cmd {
        "generator" => match rest.first().map(String::as_str) {
            Some("add") => {
                let (id, name) = match (rest.get(1), rest.get(2)) {
                    (Some(i), Some(n)) => (i.clone(), n.clone()),
                    _ => usage(),
                };
                let kind = rest.get(3).cloned().unwrap_or_else(|| "default".into());
                let detail = rest.get(4).cloned().unwrap_or_default();
                match store.add_generator(Generator {
                    id,
                    name,
                    kind,
                    detail,
                }) {
                    Ok(()) => dirty = true,
                    Err(e) => return fail(e),
                }
            }
            Some("list") => {
                for it in store.generators() {
                    println!("{}\t{}\t{}\t{}", it.id, it.name, it.kind, it.detail);
                }
            }
            _ => usage(),
        },
        "event" => match rest.first().map(String::as_str) {
            Some("add") => {
                let (id, subject) = match (rest.get(1), rest.get(2)) {
                    (Some(i), Some(s)) => (i.clone(), s.clone()),
                    _ => usage(),
                };
                let detail = rest.get(3).cloned().unwrap_or_default();
                let timestamp = match rest.get(4) {
                    Some(t) => match t.parse::<u64>() {
                        Ok(v) => v,
                        Err(_) => return fail(format!("invalid timestamp: {t}")),
                    },
                    None => now(),
                };
                match store.add_event(Event {
                    id,
                    subject,
                    detail,
                    timestamp,
                }) {
                    Ok(()) => dirty = true,
                    Err(e) => return fail(e),
                }
            }
            Some("list") => {
                for e in store.events() {
                    println!("{}\t{}\t{}\t{}", e.id, e.subject, e.timestamp, e.detail);
                }
            }
            _ => usage(),
        },
        "stats" => {
            println!("generators: {}", store.generator_count());
            println!("events: {}", store.event_count());
        }
        _ => usage(),
    }

    if dirty {
        if let Err(e) = store.save_to(&path) {
            return fail(format!("cannot save {}: {e}", path.display()));
        }
    }
    ExitCode::SUCCESS
}

/// `generate <fstab> [--root DIR] [--output FILE]` — rewrite device
/// paths to persistent UUID=/LABEL=/PARTUUID= names.
fn generate_cmd(args: &[String]) -> ExitCode {
    let mut positional = Vec::new();
    let mut root = PathBuf::from("/");
    let mut output = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                i += 1;
                match args.get(i) {
                    Some(r) => root = PathBuf::from(r),
                    None => return fail("--root requires a path"),
                }
            }
            "--output" | "-o" => {
                i += 1;
                match args.get(i) {
                    Some(o) => output = Some(PathBuf::from(o)),
                    None => return fail("--output requires a path"),
                }
            }
            a if a.starts_with('-') => return fail(format!("unknown option: {a}")),
            a => positional.push(a.to_string()),
        }
        i += 1;
    }
    let Some(fstab) = positional.first() else {
        eprintln!("usage: sigmaos-fstab-generator generate <fstab> [--root DIR] [--output FILE]");
        return ExitCode::from(2);
    };
    let text = match std::fs::read_to_string(fstab) {
        Ok(t) => t,
        Err(e) => return fail(format!("cannot read {fstab}: {e}")),
    };
    let namer = match PersistentNamer::discover(&root) {
        Ok(n) => n,
        Err(e) => return fail(e.to_string()),
    };
    let (out, changed) = match rewrite_fstab(&text, &namer) {
        Ok(v) => v,
        Err(e) => return fail(e.to_string()),
    };
    match &output {
        Some(path) => match std::fs::write(path, &out) {
            Ok(()) => {
                println!("rewrote {changed} entr(ies) -> {}", path.display());
                ExitCode::SUCCESS
            }
            Err(e) => fail(format!("cannot write {}: {e}", path.display())),
        },
        None => {
            print!("{out}");
            eprintln!("# {changed} entr(ies) rewritten ({} mappings)", namer.len());
            ExitCode::SUCCESS
        }
    }
}
