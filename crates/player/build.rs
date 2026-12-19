fn main() {
    #[cfg(feature = "ffmpeg")]
    {
        println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
        println!("cargo:rerun-if-changed=src/ffmpeg.c");
        let mut cc = cc::Build::new();
        if let Some(prefix) = std::env::var_os("FFMPEG_DIR") {
            let prefix = std::path::PathBuf::from(prefix);
            cc.include(prefix.join("include"));
            println!(
                "cargo:rustc-link-search=native={}",
                prefix.join("lib").display()
            );
        }
        cc.file("src/ffmpeg.c").compile("pt_avcodec");
        println!("cargo:rustc-link-lib=dylib=avcodec");
        println!("cargo:rustc-link-lib=dylib=avutil");
    }
}
