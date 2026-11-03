fn main() {
    linker_be_nice();
    check_xtensa_linker_available();
    generate_secrets();

    // Workaround for esp-hal#6408; see ld/rom-bt-workaround.x.
    let ld_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ld");
    println!("cargo:rerun-if-changed=ld/rom-bt-workaround.x");
    println!("cargo:rustc-link-search={}", ld_dir.display());
    println!("cargo:rustc-link-arg=-Trom-bt-workaround.x");
    // make sure linkall.x is the last linker script (otherwise might cause problems with flip-link)
    println!("cargo:rustc-link-arg=-Tlinkall.x");
}

#[cfg(unix)]
fn check_xtensa_linker_available() {
    println!("cargo:rerun-if-env-changed=PATH");

    let target = std::env::var("TARGET").unwrap_or_default();
    println!(
        "cargo:rerun-if-env-changed={}",
        cargo_linker_env_var(&target)
    );

    let linker = xtensa_linker(&target);

    let error = match std::process::Command::new(&linker)
        .arg("--version")
        .output()
    {
        Ok(_) => return,
        Err(error) => error,
    };

    let export_file = std::env::var("HOME")
        .map(|home| format!("{home}/export-esp.sh"))
        .unwrap_or_else(|_| "$HOME/export-esp.sh".to_string());

    panic!(
        "Xtensa linker `{linker}` was not found in PATH or could not be executed: {error}.\n\n\
         Xtensa targets on Unix require espup's environment export file to be sourced before building.\n\
         Try: `source {export_file}`\n\n\
         If the export file does not exist, run `espup install` first.\n\
         For more details, see:\n\
         https://github.com/esp-rs/espup?tab=readme-ov-file#environment-variables-setup"
    );
}

#[cfg(not(unix))]
fn check_xtensa_linker_available() {}

#[cfg(unix)]
fn xtensa_linker(target: &str) -> String {
    if let Some(linker) = cargo_configured_linker(target) {
        return linker;
    }

    target
        .strip_prefix("xtensa-")
        .and_then(|target| target.strip_suffix("-none-elf"))
        .map(|chip| format!("xtensa-{chip}-elf-gcc"))
        .unwrap_or_else(|| "xtensa-esp32-elf-gcc".to_string())
}

#[cfg(unix)]
fn cargo_configured_linker(target: &str) -> Option<String> {
    std::env::var(cargo_linker_env_var(target)).ok()
}

#[cfg(unix)]
fn cargo_linker_env_var(target: &str) -> String {
    let target = target.replace('-', "_").to_ascii_uppercase();
    format!("CARGO_TARGET_{target}_LINKER")
}

fn linker_be_nice() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() > 1 {
        let kind = &args[1];
        let what = &args[2];

        match kind.as_str() {
            "undefined-symbol" => match what.as_str() {
                what if what.starts_with("_defmt_") => {
                    eprintln!();
                    eprintln!(
                        "💡 `defmt` not found - make sure `defmt.x` is added as a linker script and you have included `use defmt_rtt as _;`"
                    );
                    eprintln!();
                }
                "_stack_start" => {
                    eprintln!();
                    eprintln!("💡 Is the linker script `linkall.x` missing?");
                    eprintln!();
                }
                what if what.starts_with("esp_rtos_") => {
                    eprintln!();
                    eprintln!(
                        "💡 `esp-radio` has no scheduler enabled. Make sure you have initialized `esp-rtos` or provided an external scheduler."
                    );
                    eprintln!();
                }
                "embedded_test_linker_file_not_added_to_rustflags" => {
                    eprintln!();
                    eprintln!(
                        "💡 `embedded-test` not found - make sure `embedded-test.x` is added as a linker script for tests"
                    );
                    eprintln!();
                }
                "free"
                | "malloc"
                | "calloc"
                | "get_free_internal_heap_size"
                | "malloc_internal"
                | "realloc_internal"
                | "calloc_internal"
                | "free_internal" => {
                    eprintln!();
                    eprintln!(
                        "💡 Did you forget the `esp-alloc` dependency or didn't enable the `compat` feature on it?"
                    );
                    eprintln!();
                }
                _ => (),
            },
            // we don't have anything helpful for "missing-lib" yet
            _ => {
                std::process::exit(1);
            }
        }

        std::process::exit(0);
    }

    println!(
        "cargo:rustc-link-arg=-Wl,--error-handling-script={}",
        std::env::current_exe().unwrap().display()
    );
}

/// Embeds secrets from `keys/` (gitignored) as constants in
/// `$OUT_DIR/secrets.rs`. Missing files become `None`, so the firmware still
/// builds without them. Error messages never include file contents.
fn generate_secrets() {
    use std::fmt::Write as _;

    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut out = String::new();

    // Victron Instant Readout key: 32 hex chars (16 bytes).
    let victron = root.join("keys/victron.key");
    println!("cargo:rerun-if-changed={}", victron.display());
    match std::fs::read_to_string(&victron) {
        Ok(text) => {
            let hex = text.trim();
            let bytes = decode_hex(hex).unwrap_or_else(|| {
                panic!(
                    "keys/victron.key must be 32 hex characters (got {} chars)",
                    hex.len()
                )
            });
            let bytes: [u8; 16] = bytes
                .try_into()
                .unwrap_or_else(|_| panic!("keys/victron.key must be 16 bytes"));
            writeln!(
                out,
                "pub const VICTRON_KEY: Option<[u8; 16]> = Some({bytes:?});"
            )
            .unwrap();
        }
        Err(_) => {
            println!("cargo:warning=keys/victron.key not found; Victron decoding disabled");
            out.push_str("pub const VICTRON_KEY: Option<[u8; 16]> = None;\n");
        }
    }

    // OTA upload token: any non-empty printable ASCII, no whitespace.
    let token = root.join("keys/ota.token");
    println!("cargo:rerun-if-changed={}", token.display());
    match std::fs::read_to_string(&token) {
        Ok(text) => {
            let t = text.trim();
            assert!(
                t.len() >= 16 && t.bytes().all(|b| b.is_ascii_graphic()),
                "keys/ota.token must be >= 16 printable non-space ASCII chars"
            );
            writeln!(out, "pub const OTA_TOKEN: Option<&str> = Some({t:?});").unwrap();
        }
        Err(_) => {
            println!("cargo:warning=keys/ota.token not found; OTA updates disabled");
            out.push_str("pub const OTA_TOKEN: Option<&str> = None;\n");
        }
    }

    // Build identifier, so we can tell which image is running after an OTA.
    let git = std::process::Command::new("git")
        .args(["describe", "--always", "--dirty"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into());
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    writeln!(out, "pub const BUILD_ID: &str = \"{git}@{secs}\";").unwrap();
    // Re-run when the git state changes.
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
    // ...and on any source change, so every distinct image gets a new id.
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");

    let dest = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("secrets.rs");
    std::fs::write(dest, out).unwrap();
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}
