//! Finds the OpenH264 library, or downloads it from Cisco.
//!
//! Compiling it instead would take a C++ compiler and nasm, and without nasm it costs three times the CPU.

use std::ffi::OsString;
use std::io::{Error, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;
use std::{env, fs, process, thread};

use openh264::OpenH264API;

/// Names under which systems install it. The 8 stands for the interface that the `openh264` crate is
/// made for. Windows has no such custom, so there we look for Cisco's file.
const INSTALLED: &[&str] = if cfg!(target_os = "macos") {
    &["libopenh264.8.dylib", "/opt/homebrew/lib/libopenh264.8.dylib", "/usr/local/lib/libopenh264.8.dylib"]
} else if cfg!(unix) {
    &["libopenh264.so.8"]
} else {
    &[]
};

/// Cisco's build for this computer. The `openh264` crate knows the checksum of each.
const CISCO: Option<&str> = if cfg!(all(windows, target_arch = "x86_64")) {
    Some("openh264-2.6.0-win64.dll")
} else if cfg!(all(windows, target_arch = "aarch64")) {
    Some("openh264-2.6.0-win-arm64.dll")
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("libopenh264-2.6.0-mac-arm64.dylib")
} else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
    Some("libopenh264-2.6.0-mac-x64.dylib")
} else if cfg!(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64")) {
    Some("libopenh264-2.6.0-linux64.8.so")
} else if cfg!(all(target_os = "linux", target_env = "gnu", target_arch = "aarch64")) {
    Some("libopenh264-2.6.0-linux-arm64.8.so")
} else {
    None
};

const MAX_SIZE: u64 = 20 << 20;

/// The library, ready to use. The first call looks for it and may block for a download.
pub fn openh264() -> Result<OpenH264API, String> {
    static LIBRARY: OnceLock<Result<OsString, String>> = OnceLock::new();
    let library = LIBRARY.get_or_init(find).as_ref().map_err(Clone::clone)?;
    load(library).map_err(|e| format!("loading {}: {e}", library.display()))
}

fn load(library: impl AsRef<std::ffi::OsStr>) -> Result<OpenH264API, openh264::Error> {
    // SAFETY: only called with names that stand for the right interface and files that are Cisco's.
    Ok(unsafe { OpenH264API::from_blob_path_unchecked(library) }?)
}

fn find() -> Result<OsString, String> {
    if let Some(name) = INSTALLED.iter().find(|n| load(n).is_ok()) {
        return Ok(name.into());
    }
    let missing = "recording needs OpenH264 2.6 or newer. Install it (libopenh264-8 on Debian) or set MEETKIT_RECORDING=off";
    let file = CISCO.ok_or(missing)?;
    let cache = env::home_dir().ok_or(missing)?.join(".cache").join("meetkit");
    let beside = env::current_exe().ok().and_then(|p| Some(p.parent()?.to_owned()));
    let path = env::var_os("PATH").filter(|_| cfg!(windows)).unwrap_or_default();
    let folders = beside.into_iter().chain([cache.clone()]).chain(env::split_paths(&path));
    if let Some(found) = folders.map(|f| f.join(file)).find(|p| is_ciscos(p)) {
        return Ok(found.into());
    }
    let to = cache.join(file);
    download(file, &to).map_err(|e| format!("{missing}. Downloading it from Cisco failed: {e}"))?;
    Ok(to.into())
}

/// Compares the checksum, so that nothing else ever gets loaded.
fn is_ciscos(file: &Path) -> bool {
    file.is_file() && OpenH264API::from_blob_path(file).is_ok()
}

fn download(file: &str, to: &Path) -> Result<(), String> {
    let url = format!("https://ciscobinary.openh264.org/{file}.bz2");
    tracing::info!(url, to = %to.display(), "downloading the OpenH264 Video Codec provided by Cisco Systems, Inc.");
    let packed = fetch(url)?;
    let mut library = vec![];
    let unpacked = bzip2::read::BzDecoder::new(&packed[..]).take(MAX_SIZE).read_to_end(&mut library);
    unpacked.map_err(|e| format!("unpacking: {e}"))?;

    let store = |e: Error| format!("{}: {e}", to.display());
    fs::create_dir_all(to.parent().expect("in a folder")).map_err(store)?;
    // Others may be doing the same right now, and must never see half a file.
    let part = PathBuf::from(format!("{}.{}", to.display(), process::id()));
    fs::write(&part, library).map_err(store)?;
    let result =
        if is_ciscos(&part) { fs::rename(&part, to).map_err(store) } else { Err("wrong checksum".into()) };
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    // Windows doesn't replace a file that another process has just finished and loaded.
    if is_ciscos(to) { Ok(()) } else { result }
}

/// On a thread of its own, because callers may be inside an async runtime, which must not be blocked on.
fn fetch(url: String) -> Result<Vec<u8>, String> {
    let work = async move {
        let client = reqwest::Client::builder().timeout(Duration::from_secs(60)).build()?;
        let mut response = client.get(url).send().await?.error_for_status()?;
        let mut data = vec![];
        while let Some(piece) = response.chunk().await? {
            data.extend(piece);
            if data.len() as u64 > MAX_SIZE {
                break; // the checksum will be wrong
            }
        }
        Ok::<_, reqwest::Error>(data)
    };
    let run = || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
        runtime.map_err(|e| e.to_string())?.block_on(work).map_err(|e| describe(&e))
    };
    thread::spawn(run).join().unwrap_or_else(|_| Err("the download crashed".into()))
}

/// The error with its causes, since reqwest's own text leaves them out.
fn describe(e: &dyn std::error::Error) -> String {
    let causes = std::iter::successors(Some(e), |e| e.source());
    causes.map(ToString::to_string).collect::<Vec<_>>().join(": ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_real_library_is_accepted() {
        openh264().unwrap();
        let fake = env::temp_dir().join(format!("meetkit-openh264-{}", process::id()));
        fs::write(&fake, "not a library").unwrap();
        assert!(!is_ciscos(&fake) && !is_ciscos(&env::temp_dir()));
        fs::remove_file(fake).unwrap();
    }
}
