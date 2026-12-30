use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const GPU_MODEL: &str = "zenz-v3.2-small.gguf";
pub const GPU_BYTES: u64 = 73_871_936;
pub const GPU_SHA256: &str = "29c223d4c23327b80fd13ebb5ab2555057a46317997d5da391584ffbef0db673";

pub fn user_model() -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("APPDATA")?);
    root.is_absolute()
        .then(|| root.join("Azookey").join("models").join(GPU_MODEL))
}

pub fn verified(path: &Path) -> bool {
    open_verified(path).is_some()
}

// llama reopens the model by name, including when recreating a converter.
// Keep the verified handle in the server for as long as that path can be used.
fn open_read_only(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
        options.share_mode(FILE_SHARE_READ.0);
    }
    options.open(path)
}

pub fn open_verified(path: &Path) -> Option<std::fs::File> {
    let mut file = open_read_only(path).ok()?;
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() == GPU_BYTES)
    {
        return None;
    }
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).ok()?;
    (format!("{:x}", hash.finalize()) == GPU_SHA256).then_some(file)
}

#[cfg(all(test, windows))]
#[test]
fn model_handle_allows_readers_but_denies_writes_and_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(GPU_MODEL);
    std::fs::write(&path, b"original").unwrap();
    let guard = open_read_only(&path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"original");
    assert!(std::fs::write(&path, b"replacement").is_err());
    assert!(std::fs::rename(&path, dir.path().join("old")).is_err());
    assert!(std::fs::remove_file(&path).is_err());
    drop(guard);
    std::fs::remove_file(path).unwrap();
}

// Resolve once per server spawn so the DLL search path and Swift model stay paired.
pub fn runtime(install: &Path, requested: &str) -> (&'static str, PathBuf) {
    resolve(install, requested, user_model(), verified)
}

fn resolve(
    install: &Path,
    requested: &str,
    user: Option<PathBuf>,
    valid: impl Fn(&Path) -> bool,
) -> (&'static str, PathBuf) {
    if matches!(requested, "cuda" | "vulkan") {
        if let Some(model) = user
            .into_iter()
            .chain([install.join(GPU_MODEL)])
            .find(|p| valid(p))
        {
            return (
                if requested == "cuda" {
                    "cuda"
                } else {
                    "vulkan"
                },
                model,
            );
        }
    }
    ("cpu", install.join("zenz.gguf"))
}

#[test]
fn runtime_selection_prefers_user_then_legacy_then_cpu() {
    let root = Path::new("install");
    let user = Path::new("user").join(GPU_MODEL);
    let legacy = root.join(GPU_MODEL);
    let cpu = ("cpu", root.join("zenz.gguf"));
    for backend in ["cuda", "vulkan"] {
        assert_eq!(
            resolve(root, backend, Some(user.clone()), |_| true),
            (backend, user.clone())
        );
        assert_eq!(
            resolve(root, backend, Some(user.clone()), |p| p == legacy),
            (backend, legacy.clone())
        );
        assert_eq!(resolve(root, backend, None, |_| false), cpu);
    }
    for backend in ["cpu", "unknown"] {
        assert_eq!(
            resolve(root, backend, Some(user.clone()), |_| panic!(
                "unexpected IO"
            )),
            cpu
        );
    }
}

#[test]
#[ignore = "requires pinned GGUF files"]
fn verify_real_models() {
    let path = |name| PathBuf::from(std::env::var_os(name).unwrap());
    assert!(verified(&path("ZENZ_V32")));
    assert!(!verified(&path("ZENZ_HC4")));
}

#[test]
fn renamed_or_truncated_model_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(GPU_MODEL);
    std::fs::write(&path, b"GGUF").unwrap();
    assert!(!verified(&path));
    assert_eq!(runtime(dir.path(), "cpu").1, dir.path().join("zenz.gguf"));
}
