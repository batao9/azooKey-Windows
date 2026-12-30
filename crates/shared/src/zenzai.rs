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
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() == GPU_BYTES)
    {
        return false;
    }
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).is_ok() && format!("{:x}", hash.finalize()) == GPU_SHA256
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
