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

#[cfg(test)]
mod tests {
    #[test]
    fn cpu_avx2_support_implies_base_cpu_avx_support() {
        if super::zenzai_cpu_avx2_supported() {
            assert!(super::zenzai_cpu_backend_supported());
        }
    }
}
