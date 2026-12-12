use std::path::Path;

pub fn zenzai_cpu_backend_supported() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        std::is_x86_feature_detected!("avx")
    }

    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        false
    }
}

pub fn zenzai_cpu_avx2_supported() -> bool {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        // Match the full x86-64-v3 / MSVC /arch:AVX2 ISA set emitted by llama.cpp win-avx2 builds.
        std::is_x86_feature_detected!("avx2")
            && std::is_x86_feature_detected!("fma")
            && std::is_x86_feature_detected!("f16c")
            && std::is_x86_feature_detected!("bmi1")
            && std::is_x86_feature_detected!("bmi2")
    }

    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        false
    }
}

const LLAMA_CPU_AVX2_REQUIRED_DLLS: &[&str] = &[
    "llama.dll",
    "ggml.dll",
    "ggml-base.dll",
    "ggml-cpu.dll",
    "ggml-rpc.dll",
    "llava_shared.dll",
];

pub fn zenzai_backend_dir(
    install_dir: &Path,
    backend: &str,
    cpu_avx2_supported: bool,
) -> &'static str {
    match backend {
        "cuda" => "llama_cuda",
        "vulkan" => "llama_vulkan",
        _ if cpu_avx2_supported => {
            let path = install_dir.join("llama_cpu_avx2");
            if LLAMA_CPU_AVX2_REQUIRED_DLLS
                .iter()
                .all(|dll| path.join(dll).is_file())
            {
                "llama_cpu_avx2"
            } else {
                "llama_cpu"
            }
        }
        _ => "llama_cpu",
    }
}

#[cfg(test)]
mod tests {
    use super::{zenzai_backend_dir, LLAMA_CPU_AVX2_REQUIRED_DLLS};

    #[test]
    fn cpu_avx2_support_implies_base_cpu_avx_support() {
        if super::zenzai_cpu_avx2_supported() {
            assert!(super::zenzai_cpu_backend_supported());
        }
    }

    #[test]
    fn backend_dir_selects_avx2_only_when_supported_and_complete() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let avx2_dir = root.join("llama_cpu_avx2");
        assert_eq!(zenzai_backend_dir(root, "cpu", true), "llama_cpu");

        std::fs::create_dir(&avx2_dir).unwrap();
        for dll in &LLAMA_CPU_AVX2_REQUIRED_DLLS[..LLAMA_CPU_AVX2_REQUIRED_DLLS.len() - 1] {
            std::fs::write(avx2_dir.join(dll), b"stub").unwrap();
        }
        assert_eq!(zenzai_backend_dir(root, "cpu", true), "llama_cpu");

        let last = LLAMA_CPU_AVX2_REQUIRED_DLLS.last().unwrap();
        std::fs::write(avx2_dir.join(last), b"stub").unwrap();
        assert_eq!(zenzai_backend_dir(root, "cpu", true), "llama_cpu_avx2");
        assert_eq!(zenzai_backend_dir(root, "cpu", false), "llama_cpu");
        assert_eq!(zenzai_backend_dir(root, "cuda", true), "llama_cuda");
        assert_eq!(zenzai_backend_dir(root, "vulkan", true), "llama_vulkan");
    }
}
