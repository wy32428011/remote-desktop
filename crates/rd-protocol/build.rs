use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=PROTOC");
    println!("cargo:rerun-if-env-changed=PROTOC_INCLUDE");

    // Prefer explicit host PROTOC when provided (e.g. macOS x86_64 or Linux ARM64 CI runners);
    // otherwise use the vendored host protoc binary so cross-compiling Android/iOS works offline.
    if std::env::var_os("PROTOC").is_none() {
        #[cfg(all(target_os = "windows", any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")))]
        let vendored = Some((
            protoc_bin_vendored_win32::protoc_bin_path(),
            protoc_bin_vendored_win32::include_path(),
        ));
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let vendored = Some((
            protoc_bin_vendored_linux_x86_64::protoc_bin_path(),
            protoc_bin_vendored_linux_x86_64::include_path(),
        ));
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let vendored = Some((
            protoc_bin_vendored_macos_aarch_64::protoc_bin_path(),
            protoc_bin_vendored_macos_aarch_64::include_path(),
        ));
        #[cfg(not(any(
            all(target_os = "windows", any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")),
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        )))]
        let vendored: Option<(PathBuf, PathBuf)> = None;

        if let Some((protoc, inc)) = vendored {
            std::env::set_var("PROTOC", &protoc);
            std::env::set_var("PROTOC_INCLUDE", &inc);
        }
    }

    let proto_dir = PathBuf::from("../../protocols");
    let protos = [
        proto_dir.join("session.proto"),
        proto_dir.join("auth.proto"),
        proto_dir.join("video.proto"),
        proto_dir.join("input.proto"),
        proto_dir.join("audio.proto"),
        proto_dir.join("file.proto"),
    ];

    for p in &protos {
        println!("cargo:rerun-if-changed={}", p.display());
    }

    prost_build::Config::new()
        .compile_protos(&protos, &[proto_dir])
        .expect("failed to compile protobuf schemas");
}
