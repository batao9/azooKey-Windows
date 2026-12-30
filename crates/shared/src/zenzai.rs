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
        use windows::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        options
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    options.open(path)
}

pub struct VerifiedModel {
    _file: std::fs::File,
    #[cfg(windows)]
    _directories: Vec<std::fs::File>,
}

#[cfg(windows)]
pub fn pin_directories(path: &Path, create: bool) -> Option<Vec<std::fs::File>> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    if !path.is_absolute()
        || path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return None;
    }
    // Open from the root down without following junctions. Deny directory
    // rename/delete while allowing ordinary reads and writes to siblings.
    let parents: Vec<_> = path.parent()?.ancestors().collect();
    let mut handles = Vec::new();
    for parent in parents.into_iter().rev().skip(1) {
        let mut options = std::fs::OpenOptions::new();
        options
            .access_mode((FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY).0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0);
        let dir = match options.open(parent) {
            Err(e) if create && e.kind() == std::io::ErrorKind::NotFound => {
                // Only create one component beneath the already pinned parent.
                std::fs::create_dir(parent).ok()?;
                options.open(parent).ok()?
            }
            result => result.ok()?,
        };
        let metadata = dir.metadata().ok()?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return None;
        }
        handles.push(dir);
    }
    Some(handles)
}

#[cfg(windows)]
fn final_path(file: &std::fs::File) -> Option<PathBuf> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED},
    };
    let mut buf = vec![0u16; 32768];
    // The borrowed file stays open and the API receives the slice's capacity.
    let len = unsafe {
        GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut buf, FILE_NAME_NORMALIZED)
    } as usize;
    (len > 0 && len < buf.len()).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..len])))
}

#[cfg(windows)]
fn matches_pinned_path(dirs: &[std::fs::File], file: &std::fs::File, path: &Path) -> Option<()> {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let mut child = final_path(file)?;
    if child.file_name()? != path.file_name()? {
        return None;
    }
    for dir in dirs.iter().rev() {
        if dir.metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            || child.parent()? != final_path(dir)?
        {
            return None;
        }
        child.pop();
    }
    Some(())
}

pub fn open_verified(path: &Path) -> Option<VerifiedModel> {
    #[cfg(windows)]
    let directories = pin_directories(path, false)?;
    let mut file = open_read_only(path).ok()?;
    #[cfg(windows)]
    matches_pinned_path(&directories, &file, path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if file.metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return None;
        }
    }
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() == GPU_BYTES)
    {
        return None;
    }
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).ok()?;
    (format!("{:x}", hash.finalize()) == GPU_SHA256).then_some(VerifiedModel {
        _file: file,
        #[cfg(windows)]
        _directories: directories,
    })
}

#[cfg(all(test, windows))]
#[test]
fn model_handle_allows_readers_but_denies_writes_and_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("models");
    std::fs::create_dir(&parent).unwrap();
    let path = parent.join(GPU_MODEL);
    let directories = pin_directories(&path, false).unwrap();
    assert!(std::fs::rename(&parent, dir.path().join("moved")).is_err());
    drop(directories);
    std::fs::write(&path, b"original").unwrap();
    let guard = open_read_only(&path).unwrap();
    let parents = pin_directories(&path, false).unwrap();
    assert!(matches_pinned_path(&parents, &guard, &path).is_some());
    let other = dir.path().join(GPU_MODEL);
    std::fs::write(&other, b"other").unwrap();
    assert!(matches_pinned_path(&parents, &open_read_only(&other).unwrap(), &path).is_none());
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

pub fn server_runtime(install: &Path, config: &crate::AppConfig) -> (&'static str, PathBuf) {
    runtime(
        install,
        if config.zenzai.enable {
            &config.zenzai.backend
        } else {
            "cpu"
        },
    )
}

#[test]
fn disabled_gpu_uses_cpu_runtime_without_changing_saved_backend() {
    let mut config = crate::AppConfig::default();
    config.zenzai.backend = "vulkan".into();
    config.zenzai.enable = false;
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        server_runtime(dir.path(), &config),
        runtime(dir.path(), "cpu")
    );
    assert_eq!(config.zenzai.backend, "vulkan");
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
