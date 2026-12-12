//! The target triple this crate is built for, as `MCPWARP_TARGET`: a
//! runtimes stage for another one is never loaded (`processes::runtimes`).

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let target = std::env::var("TARGET").expect("cargo sets TARGET for build scripts");
    println!("cargo::rustc-env=MCPWARP_TARGET={target}");
}
