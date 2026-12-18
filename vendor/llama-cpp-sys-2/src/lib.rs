//! See [llama-cpp-2](https://crates.io/crates/llama-cpp-2) for a documented and safe API.

#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(unpredictable_function_pointer_comparisons)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

#[cfg(test)]
mod tests {
    #[test]
    fn cxx_stdlib_link_directive_is_not_duplicated() {
        let out_dir = env!("OUT_DIR");
        let output_path = std::path::Path::new(out_dir)
            .parent()
            .expect("OUT_DIR should have a parent build directory")
            .join("output");
        let output = std::fs::read_to_string(&output_path).unwrap_or_else(|err| {
            panic!(
                "failed to read build script output {}: {err}",
                output_path.display()
            );
        });
        let cxx_link_count = output
            .lines()
            .filter(|line| *line == "cargo:rustc-link-lib=c++")
            .count();
        assert!(
            cxx_link_count <= 1,
            "build.rs emitted cargo:rustc-link-lib=c++ {cxx_link_count} times; \
             the cc crate auto-link plus the explicit Apple println must not both fire"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            cxx_link_count, 1,
            "macOS must still link libc++ exactly once via the explicit Apple directive"
        );
    }
}

/// Compile-time path to the built GGML backend modules directory.
/// Populated by build.rs from `GGML_BACKENDS_DIR`.
/// None on static builds or when the feature is disabled.
pub const BACKENDS_DIR: Option<&str> = option_env!("GGML_BACKENDS_DIR");

// chatx: wuffs stubs — llama.cpp's mtmd helper decodes images through wuffs
// (v0.4), but skia's prebuilt bundles wuffs v0.3; both define the same C
// symbol names, and having both in one link fails (LNK2005 on Windows).
// chatx's STT is audio-only (MtmdBitmap::from_audio_data →
// mtmd_bitmap_init_from_audio — no wuffs involved), so the mtmd image/vision
// path is never used: build.rs deliberately does NOT link vendor-wuffs, and
// these stubs satisfy the three wuffs references mtmd-helper.cpp carries.
// They report "not an image" / NULL, which mtmd-helper handles gracefully
// (falls back to its video-decoder path, then errors).
#[cfg(feature = "mtmd")]
mod wuffs_stubs {
    use std::os::raw::{c_int, c_void};

    /// `int wuffs_image_info_from_memory(const u8*, size_t, int*, int*)`
    /// — always reports "not an image".
    #[no_mangle]
    pub extern "C" fn wuffs_image_info_from_memory(
        _buffer: *const u8,
        _len: usize,
        _x: *mut c_int,
        _y: *mut c_int,
    ) -> c_int {
        0
    }

    /// `unsigned char* wuffs_image_load_rgb_from_memory(const u8*, size_t, int*, int*)`
    /// — always NULL; mtmd-helper checks for NULL and falls back.
    #[no_mangle]
    pub extern "C" fn wuffs_image_load_rgb_from_memory(
        _buffer: *const u8,
        _len: usize,
        _x: *mut c_int,
        _y: *mut c_int,
    ) -> *mut c_void {
        std::ptr::null_mut()
    }

    /// `void wuffs_image_free(void*)` — no-op.
    #[no_mangle]
    pub extern "C" fn wuffs_image_free(_data: *mut c_void) {}
}
