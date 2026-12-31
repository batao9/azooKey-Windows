use sha2::{Digest, Sha256};
use shared::zenzai::{
    runtime, user_model, uses_v32_model, GPU_BYTES as BYTES, GPU_SHA256, MODEL_V32_SMALL,
};
use std::io::Write;
use std::sync::Mutex;
use tauri::ipc::Channel;
use tokio::sync::watch;

const URL: &str = "https://huggingface.co/Miwa-Keita/zenz-v3.2-small-gguf/resolve/c67e03e07d215c869f591b274c1631170d3e11fe/ggml-model-Q5_K_M.gguf";
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Running,
    Cancelled,
    Publishing,
}
struct Active {
    id: Option<String>,
    tx: watch::Sender<Phase>,
}
static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);

struct ActiveGuard;

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[tauri::command]
pub async fn gpu_model_status() -> Result<(bool, bool, String), String> {
    tauri::async_runtime::spawn_blocking(|| {
        let user = user_model().ok_or("APPDATA")?;
        let exe = std::env::current_exe().map_err(|_| "exe")?;
        let (backend, path) = runtime(exe.parent().ok_or("install")?, "cuda", MODEL_V32_SMALL);
        let ready = backend == "cuda";
        let display = if ready { &path } else { &user };
        let exists = shared::zenzai::pin_directories(&user, false)
            .is_some_and(|_parents| user.symlink_metadata().is_ok_and(|m| m.is_file()));
        Ok((ready, exists, display.display().to_string()))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn delete_gpu_model() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(|| {
        let _guard = ActiveGuard::acquire(None)?.0;
        remove_model(&user_model().ok_or("APPDATA")?).map_err(|e| e.to_string())?;
        if let Err(error) = clear_stale_gpu_restart() {
            eprintln!("Failed to clear stale GPU restart marker: {error}");
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

fn remove_model(path: &std::path::Path) -> anyhow::Result<()> {
    let _parents = shared::zenzai::pin_directories(path, false)
        .ok_or_else(|| anyhow::anyhow!("unsafe model directory"))?;
    anyhow::ensure!(path.symlink_metadata()?.is_file());
    std::fs::remove_file(path)?;
    Ok(())
}

impl ActiveGuard {
    fn acquire(id: Option<String>) -> Result<(Self, watch::Sender<Phase>), String> {
        let mut slot = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return Err("busy".into());
        }
        let (tx, _) = watch::channel(Phase::Running);
        *slot = Some(Active { id, tx: tx.clone() });
        Ok((Self, tx))
    }
}

#[tauri::command]
pub fn cancel_gpu_model(id: String) {
    if let Some(active) = ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if active.id.as_deref() == Some(id.as_str()) {
            transition(&active.tx, Phase::Cancelled);
        }
    }
}

#[tauri::command]
pub async fn download_gpu_model(id: String, progress: Channel<u64>) -> Result<(), String> {
    let (_guard, tx) = ActiveGuard::acquire(Some(id))?;
    let mut rx = tx.subscribe();
    progress.send(0).map_err(|_| "cancelled")?;
    tokio::select! {
        biased;
        _ = rx.wait_for(|phase| *phase == Phase::Cancelled) => Err("cancelled".into()),
        result = download(progress, &tx) => result.map_err(|_| {
            if *tx.borrow() == Phase::Cancelled { "cancelled" } else { "download" }.to_string()
        }),
    }
}

fn transition(tx: &watch::Sender<Phase>, next: Phase) -> bool {
    tx.send_if_modified(|phase| {
        if *phase != Phase::Running {
            return false;
        }
        *phase = next;
        true
    })
}

async fn download(progress: Channel<u64>, tx: &watch::Sender<Phase>) -> anyhow::Result<()> {
    let path = user_model().ok_or_else(|| anyhow::anyhow!("APPDATA"))?;
    let response = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(30))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()?
        .get(URL)
        .send()
        .await?;
    save_model(response, &path, BYTES, GPU_SHA256, tx, |p| {
        Ok(progress.send(p)?)
    })
    .await?;
    // Keep Apply available across navigation for upgrades currently using CPU.
    if let Err(error) = mark_gpu_restart() {
        eprintln!("Failed to mark GPU model for restart: {error}");
    }
    Ok(())
}

fn mark_gpu_restart() -> anyhow::Result<()> {
    let _guard = super::ConfigWriteGuard::acquire()?;
    let config = shared::AppConfig::read()?;
    if uses_v32_model(&config) {
        let marker =
            super::PendingZenzaiRestart::path(&config.zenzai.backend, &config.zenzai.model)?;
        // Preserve an existing config/enable restart marker so deleting the
        // downloaded file later cannot clear an unrelated retry.
        if super::PendingZenzaiRestart::read(&marker).is_none_or(|m| m.is_download_only()) {
            super::PendingZenzaiRestart::write_download(&marker)?;
        }
    }
    Ok(())
}

fn clear_stale_gpu_restart() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let install = exe.parent().ok_or_else(|| anyhow::anyhow!("install"))?;
    clear_stale_gpu_restart_in(install)
}

fn clear_stale_gpu_restart_in(install: &std::path::Path) -> anyhow::Result<()> {
    // Check model availability outside the config lock (never hash under lock).
    if runtime(install, "cuda", MODEL_V32_SMALL).0 != "cpu" {
        return Ok(());
    }
    let _guard = super::ConfigWriteGuard::acquire()?;
    let config = shared::AppConfig::read()?;
    if uses_v32_model(&config) && !user_model().is_some_and(|path| path.exists()) {
        let marker =
            super::PendingZenzaiRestart::path(&config.zenzai.backend, &config.zenzai.model)?;
        if super::PendingZenzaiRestart::read(&marker).is_some_and(|m| m.is_download_only()) {
            std::fs::remove_file(&marker)?;
        }
    }
    Ok(())
}

async fn save_model(
    response: reqwest::Response,
    path: &std::path::Path,
    bytes: u64,
    expected: &str,
    tx: &watch::Sender<Phase>,
    progress: impl Fn(u64) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut response = response.error_for_status()?;
    let dir = path.parent().unwrap();
    let _parents = shared::zenzai::pin_directories(path, true)
        .ok_or_else(|| anyhow::anyhow!("unsafe model directory"))?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    let mut digest = Sha256::new();
    let mut count = 0;
    let mut percent = 0;
    while let Some(chunk) = response.chunk().await? {
        count += chunk.len() as u64;
        anyhow::ensure!(count <= bytes);
        digest.update(&chunk);
        file.write_all(&chunk)?;
        if count * 100 / bytes > percent {
            percent = count * 100 / bytes;
            progress(percent)?;
        }
    }
    anyhow::ensure!(count == bytes && format!("{:x}", digest.finalize()) == expected);
    file.as_file().sync_all()?;
    anyhow::ensure!(transition(tx, Phase::Publishing));
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[cfg(windows)]
    #[test]
    fn junction_cannot_redirect_model_changes() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("outside");
        std::fs::create_dir(&target).unwrap();
        let original = target.join("model.gguf");
        std::fs::write(&original, b"original").unwrap();
        assert!(std::process::Command::new("cmd.exe")
            .current_dir(root.path())
            .args(["/d", "/c", "mklink", "/J", "models", "outside"])
            .status()
            .unwrap()
            .success());
        let path = root.path().join("models").join("model.gguf");
        assert!(remove_model(&path).is_err());
        assert!(shared::zenzai::pin_directories(&path, true).is_none());
        assert_eq!(std::fs::read(original).unwrap(), b"original");
    }

    #[tokio::test]
    async fn only_verified_complete_downloads_replace_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.gguf");
        let hash = format!("{:x}", Sha256::digest(b"new"));
        for case in [
            "offline",
            "interrupted",
            "bad hash",
            "oversized",
            "cancelled",
            "valid",
        ] {
            std::fs::write(&path, b"old").unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let mut used = 0;
                while !request[..used].windows(4).any(|part| part == b"\r\n\r\n") {
                    let n = stream.read(&mut request[used..]).await.unwrap();
                    assert!(n > 0, "incomplete request headers");
                    used += n;
                }
                if case == "offline" {
                    return;
                }
                let length = if case == "interrupted" { 4 } else { 3 };
                let body = if case == "bad hash" { "bad" } else { "new" };
                stream
                    .write_all(
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{body}")
                            .as_bytes(),
                    )
                    .await
                    .unwrap();
            });
            let result = async {
                let response = reqwest::Client::builder()
                    .no_proxy()
                    .build()?
                    .get(url)
                    .send()
                    .await?;
                let (tx, _) = watch::channel(Phase::Running);
                save_model(
                    response,
                    &path,
                    if case == "oversized" { 2 } else { 3 },
                    &hash,
                    &tx,
                    |p| {
                        if case == "cancelled" {
                            assert!(transition(&tx, Phase::Cancelled));
                        }
                        assert!(p <= 100);
                        Ok(())
                    },
                )
                .await
            }
            .await;
            server.await.unwrap();
            assert_eq!(result.is_ok(), case == "valid", "{case}");
            assert_eq!(
                std::fs::read(&path).unwrap(),
                if case == "valid" { b"new" } else { b"old" }
            );
            assert_eq!(dir.path().read_dir().unwrap().count(), 1);
        }
    }

    #[test]
    fn clearing_stale_gpu_restart_removes_download_marker_but_preserves_config_marker() {
        let _lock = crate::test_env_lock();
        let temp = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("APPDATA");
        unsafe {
            std::env::set_var("APPDATA", temp.path());
        }
        let _restore = scopeguard_restore_appdata(previous);

        for (backend, model) in [("vulkan", MODEL_V32_SMALL), ("cpu", MODEL_V32_SMALL)] {
            let mut config = shared::AppConfig::default();
            config.zenzai.backend = backend.into();
            config.zenzai.model = model.into();
            config.write().unwrap();

            // Download-originated marker is cleared when no verified model remains.
            mark_gpu_restart().unwrap();
            let marker = crate::PendingZenzaiRestart::path(backend, model).unwrap();
            assert!(marker.exists());
            clear_stale_gpu_restart_in(temp.path()).unwrap();
            assert!(!marker.exists());

            // Config/enable-originated marker must NOT be cleared by model deletion.
            crate::PendingZenzaiRestart::write(&marker).unwrap();
            mark_gpu_restart().unwrap();
            clear_stale_gpu_restart_in(temp.path()).unwrap();
            assert!(marker.exists());
            std::fs::remove_file(&marker).unwrap();
        }
    }

    fn scopeguard_restore_appdata(previous: Option<std::ffi::OsString>) -> impl Drop {
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(value) => std::env::set_var("APPDATA", value),
                        None => std::env::remove_var("APPDATA"),
                    }
                }
            }
        }
        Restore(previous)
    }

    #[test]
    fn active_guard_releases_slot_on_drop() {
        let _lock = crate::test_env_lock();
        {
            let (_guard, tx) = ActiveGuard::acquire(Some("old".into())).unwrap();
            assert!(ActiveGuard::acquire(None).is_err());
            cancel_gpu_model("old".into());
            assert!(*tx.borrow() == Phase::Cancelled);
        }
        {
            let (_guard, tx) = ActiveGuard::acquire(Some("new".into())).unwrap();
            cancel_gpu_model("old".into());
            assert!(transition(&tx, Phase::Publishing));
            cancel_gpu_model("new".into());
            assert!(*tx.borrow() == Phase::Publishing);
        }
        assert!(ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_none());
    }
}
