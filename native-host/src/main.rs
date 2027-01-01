//! `orcapo-native-host`: started by Chrome/Edge for the Orcapo extension.
//!
//! Usage:
//! - (by the browser) `orcapo-native-host chrome-extension://<id>/ …` — relay
//!   messages from stdin to the agent until the browser closes stdin.
//! - `orcapo-native-host install <extension-id>` — register this binary with
//!   Chrome and Edge for the current user (development; the installer does
//!   this for pilots).
//! - `orcapo-native-host uninstall` — remove that registration.
//!
//! stdout is the browser's channel and is never written to. Diagnostics go to
//! stderr (Chrome shows them in its log) and contain counts only.

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use orcapo_native_host as host;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("install") => match args.get(1) {
            Some(id) if host::valid_extension_id(id) => install(id),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: orcapo-native-host install <32-letter extension id from chrome://extensions>",
            )),
        },
        Some("uninstall") => uninstall(),
        _ => run(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("orcapo-native-host: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<()> {
    let endpoint = host::endpoint()?;
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stats = host::relay(&mut input, || host::connect_agent(&endpoint), Instant::now)?;
    eprintln!(
        "orcapo-native-host: received={} forwarded={} dropped={} connects={}",
        stats.received, stats.forwarded, stats.dropped, stats.connects
    );
    Ok(())
}

fn manifest_file_name() -> String {
    format!("{}.json", host::HOST_NAME)
}

fn current_binary() -> io::Result<PathBuf> {
    std::env::current_exe()?.canonicalize()
}

#[cfg(unix)]
fn install(extension_id: &str) -> io::Result<()> {
    let manifest = host::host_manifest(&current_binary()?, extension_id);
    for dir in host::manifest_dirs(&home()?) {
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(manifest_file_name());
        std::fs::write(&path, &manifest)?;
        println!("registered {}", path.display());
    }
    println!("Restart the browser for it to pick up the host.");
    Ok(())
}

#[cfg(unix)]
fn uninstall() -> io::Result<()> {
    for dir in host::manifest_dirs(&home()?) {
        let path = dir.join(manifest_file_name());
        match std::fs::remove_file(&path) {
            Ok(()) => println!("removed {}", path.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn home() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))
}

/// Windows: the manifest sits next to the binary and each browser's registry
/// key (HKCU) points at it.
#[cfg(windows)]
fn install(extension_id: &str) -> io::Result<()> {
    let binary = current_binary()?;
    let path = binary
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "binary has no folder"))?
        .join(manifest_file_name());
    std::fs::write(&path, host::host_manifest(&binary, extension_id))?;
    for key in host::WINDOWS_REGISTRY_KEYS {
        reg(
            &["add", &format!(r"HKCU\{key}"), "/ve", "/t", "REG_SZ", "/d"],
            Some(&path.to_string_lossy()),
        )?;
        println!(r"registered HKCU\{key}");
    }
    println!("Restart the browser for it to pick up the host.");
    Ok(())
}

#[cfg(windows)]
fn uninstall() -> io::Result<()> {
    for key in host::WINDOWS_REGISTRY_KEYS {
        // Missing keys are fine.
        let _ = reg(&["delete", &format!(r"HKCU\{key}")], None);
    }
    Ok(())
}

#[cfg(windows)]
fn reg(args: &[&str], value: Option<&str>) -> io::Result<()> {
    let mut cmd = std::process::Command::new("reg");
    cmd.args(args);
    if let Some(v) = value {
        cmd.arg(v);
    }
    cmd.arg("/f");
    let status = cmd.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("reg {} failed", args[0])))
    }
}
