use std::path::Path;
use std::process::Command;

const INPUTS: &[&str] = &[
    ".cargo",
    "Cargo.lock",
    "Cargo.toml",
    "crates/ferris-blockstream",
    "crates/ferris-core",
    "crates/ferris-hal",
    "crates/ferris-input",
    "firmware/.cargo",
    "firmware/Cargo.lock",
    "firmware/Cargo.toml",
    "firmware/build.rs",
    "firmware/rtc-boot-record.x",
    "firmware/src",
    "firmware/vendor/embedded-fatfs",
    "rust-toolchain.toml",
];

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .expect("git is required to stamp firmware provenance");
    assert!(output.status.success(), "git provenance command failed");
    String::from_utf8(output.stdout).expect("git output is UTF-8")
}

fn main() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = manifest
        .parent()
        .expect("firmware lives under repository root");
    let commit = git(root, &["rev-parse", "HEAD"]);

    let mut status_args = vec!["status", "--porcelain", "--untracked-files=all", "--"];
    status_args.extend(INPUTS);
    let dirty = !git(root, &status_args).is_empty();

    let mut files_args = vec![
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
        "--",
    ];
    files_args.extend(INPUTS);
    let files = git(root, &files_args);
    // ponytail: FNV-64 is enough for identifying builds; use SHA-256 if
    // collision resistance ever becomes a requirement.
    let mut fingerprint = 0xcbf29ce484222325_u64;
    for relative in files.split('\0').filter(|path| !path.is_empty()) {
        for byte in relative.as_bytes().iter().chain([0].iter()) {
            fingerprint = (fingerprint ^ u64::from(*byte)).wrapping_mul(0x100000001b3);
        }
        for byte in std::fs::read(root.join(relative)).expect("fingerprinted source is readable") {
            fingerprint = (fingerprint ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
        fingerprint = fingerprint.wrapping_mul(0x100000001b3);
    }

    println!("cargo:rustc-env=FERRIS_GIT_COMMIT={}", commit.trim());
    println!("cargo:rustc-env=FERRIS_GIT_DIRTY={dirty}");
    println!("cargo:rustc-env=FERRIS_TREE_FINGERPRINT={fingerprint:016x}");
    let git_dir = root.join(".git");
    let head = git_dir.join("HEAD");
    println!("cargo:rerun-if-changed={}", head.display());
    println!("cargo:rerun-if-changed={}", git_dir.join("index").display());
    if let Ok(reference) = std::fs::read_to_string(&head) {
        if let Some(reference) = reference.trim().strip_prefix("ref: ") {
            println!(
                "cargo:rerun-if-changed={}",
                git_dir.join(reference).display()
            );
        }
    }
    for input in INPUTS {
        println!("cargo:rerun-if-changed={}", root.join(input).display());
    }
}
