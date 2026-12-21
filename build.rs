use std::env;
use std::path::{Path, PathBuf};

fn c_sources(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("cannot read {}: {}", dir.display(), err))
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "c"))
        .collect();
    files.sort();
    files
}

fn probe(name: &str, extra_paths: &[&str], statik: bool) -> pkg_config::Library {
    let original = env::var("PKG_CONFIG_PATH").unwrap_or_default();
    let mut paths: Vec<String> = extra_paths
        .iter()
        .filter(|p| Path::new(p).exists())
        .map(|p| p.to_string())
        .collect();
    if !original.is_empty() {
        paths.push(original.clone());
    }
    env::set_var("PKG_CONFIG_PATH", paths.join(":"));
    let lib = pkg_config::Config::new()
        .cargo_metadata(!statik)
        .probe(name)
        .unwrap_or_else(|err| panic!("pkg-config could not find {}: {}", name, err));
    env::set_var("PKG_CONFIG_PATH", original);
    lib
}

fn main() {
    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let lib = root.join("vendor/uxplay/lib");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap();

    println!("cargo:rerun-if-changed=csrc");
    println!("cargo:rerun-if-changed=vendor/uxplay/lib");

    let statik = target_os == "macos";
    let openssl = probe(
        "libcrypto",
        &[
            "/opt/homebrew/opt/openssl@3/lib/pkgconfig",
            "/usr/local/opt/openssl@3/lib/pkgconfig",
        ],
        statik,
    );
    let plist = probe("libplist-2.0", &[], statik);

    let mut build = cc::Build::new();
    build
        .include(&lib)
        .include(lib.join("playfair"))
        .include(lib.join("fairplay_v2"))
        .include(lib.join("llhttp"))
        .include(root.join("csrc"))
        .define("NOHOLD", None)
        .define("OPENSSL_API_COMPAT", Some("0x10101000L"))
        .flag_if_supported("-w")
        .opt_level(2);

    let plist_version: Vec<u32> = plist
        .version
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect();
    let plist_at_least = |major: u32, minor: u32| {
        (plist_version.first().copied().unwrap_or(0), plist_version.get(1).copied().unwrap_or(0)) >= (major, minor)
    };
    if plist_at_least(2, 1) {
        build.define("PLIST_210", None);
    }
    if plist_at_least(2, 3) {
        build.define("PLIST_230", None);
    }

    if target_os != "macos" {
        build
            .define("STANDALONE", None)
            .define("TARGET_POSIX", None)
            .define("_LINUX", None)
            .define("_REENTRANT", None)
            .define("_FILE_OFFSET_BITS", Some("64"));
        let avahi = probe("avahi-compat-libdns_sd", &[], false);
        for path in &avahi.include_paths {
            build.include(path);
        }
    }

    for path in openssl.include_paths.iter().chain(plist.include_paths.iter()) {
        build.include(path);
    }

    for dir in [
        lib.clone(),
        lib.join("playfair"),
        lib.join("fairplay_v2"),
        lib.join("llhttp"),
        lib.join("dns_sd"),
    ] {
        build.files(c_sources(&dir));
    }
    build.file(root.join("csrc/airplay_bridge.c"));
    build.compile("airplay_core");

    if target_os != "macos" {
        // Software H.264 decoding on Linux goes through libavcodec (see
        // csrc/h264_decoder.c for why OpenH264 is not enough).
        // The libraries are probed without cargo metadata first, so that
        // the static shim comes before them on the linker command line.
        let ffmpeg = ["libavcodec", "libavutil", "libswscale"];
        let mut decoder = cc::Build::new();
        decoder.include(root.join("csrc")).opt_level(2);
        for name in ffmpeg {
            for path in probe(name, &[], true).include_paths {
                decoder.include(path);
            }
        }
        decoder.file(root.join("csrc/h264_decoder.c"));
        decoder.compile("blk_h264");
        for name in ffmpeg {
            probe(name, &[], false);
        }
    }

    if target_os == "macos" {
        for (lib, name) in [(&openssl, "crypto"), (&plist, "plist-2.0")] {
            let dir = lib
                .link_paths
                .iter()
                .find(|d| d.join(format!("lib{}.a", name)).is_file())
                .unwrap_or_else(|| panic!("static lib{}.a not found", name));
            println!("cargo:rustc-link-arg={}", dir.join(format!("lib{}.a", name)).display());
        }
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
    }
}
