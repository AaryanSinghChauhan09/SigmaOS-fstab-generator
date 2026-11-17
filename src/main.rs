//! SigmaOS-arch-fstab-generator — thin CLI entry point.
//!
//! The library lives in `src/lib.rs`; this binary only wires argv/stdout.

use sigmaos_arch_fstab_generator_lib::Component;

fn main() {
    let mut component = Component::new();
    if let Err(e) = component.init().and_then(|_| component.run()) {
        eprintln!("SigmaOS-arch-fstab-generator: {e}");
        std::process::exit(1);
    }
    println!("SigmaOS-arch-fstab-generator: ok");
}
