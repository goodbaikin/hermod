fn main() {
    let fds = protox::compile(["../core/proto/node.proto"], ["../core/proto"]).unwrap();
    tonic_prost_build::configure().build_client(false).compile_fds(fds).unwrap();
    println!("cargo:rerun-if-changed=../core/proto/node.proto");

    if std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        let out = format!("{}/app.o", std::env::var("OUT_DIR").unwrap());
        let done = std::process::Command::new("x86_64-w64-mingw32-windres").args(["app.rc", "-O", "coff", "-o", &out]).current_dir("windows").status();
        assert!(done.expect("windres of llvm-mingw on PATH").success());
        println!("cargo:rustc-link-arg-bins={out}\ncargo:rerun-if-changed=windows");
    }
}
