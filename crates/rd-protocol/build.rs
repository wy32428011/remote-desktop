use std::path::PathBuf;

fn main() {
    #[cfg(target_os = "windows")]
    let (protoc, inc) = (
        protoc_bin_vendored_win32::protoc_bin_path(),
        protoc_bin_vendored_win32::include_path(),
    );
    #[cfg(target_os = "linux")]
    let (protoc, inc) = (
        protoc_bin_vendored_linux_x86_64::protoc_bin_path(),
        protoc_bin_vendored_linux_x86_64::include_path(),
    );
    #[cfg(target_os = "macos")]
    let (protoc, inc) = (
        protoc_bin_vendored_macos_aarch_64::protoc_bin_path(),
        protoc_bin_vendored_macos_aarch_64::include_path(),
    );

    std::env::set_var("PROTOC", &protoc);
    std::env::set_var("PROTOC_INCLUDE", &inc);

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
