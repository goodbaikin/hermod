fn main() {
    let fds = protox::compile(["proto/node.proto"], ["proto"]).unwrap();
    tonic_prost_build::configure().build_server(false).compile_fds(fds).unwrap();
    println!("cargo:rerun-if-changed=proto/node.proto");
}
