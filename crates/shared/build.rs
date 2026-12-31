use serde::Deserialize;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuildInfo {
    version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppVersion {
    version: String,
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> T {
    let data = fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
    serde_json::from_str(&data)
        .unwrap_or_else(|error| panic!("failed to parse {}: {error}", path.display()))
}

fn emit_build_version(crate_root: &Path) {
    let repo_root = crate_root.join("../..");
    let generated_path = repo_root.join("target/azookey-build/build-info.json");
    let source_path = repo_root.join("app-version.json");
    println!("cargo:rerun-if-changed={}", generated_path.display());
    println!("cargo:rerun-if-changed={}", source_path.display());

    let version = if generated_path.is_file() {
        read_json::<BuildInfo>(&generated_path).version
    } else {
        read_json::<AppVersion>(&source_path).version
    };
    println!("cargo:rustc-env=AZOOKEY_BUILD_VERSION={version}");
}

fn main() {
    let project_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
    let crate_root = PathBuf::from(&project_dir);
    emit_build_version(&crate_root);

    let out_dir = env::var("OUT_DIR").unwrap();

    tonic_build::configure()
        .build_server(true)
        .file_descriptor_set_path(PathBuf::from(out_dir).join("azookey_service_descriptor.bin"))
        .compile_protos(
            &[
                format!("{}/service.proto", project_dir),
                format!("{}/window.proto", project_dir),
            ],
            &[project_dir],
        )
        .unwrap();
}
