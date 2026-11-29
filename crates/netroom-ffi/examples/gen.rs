//! 生成 netroom.h：`cargo run -p netroom-ffi --example gen`
//!
//! 产物是本 crate 的 `bindings/netroom.h`——它随 crate 包一起发布，引擎侧
//! 不必 clone 仓库就能拿到头文件。
use std::path::PathBuf;

fn main() {
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config =
        cbindgen::Config::from_file(crate_dir.join("cbindgen.toml")).expect("读取 cbindgen.toml");
    let bindings = cbindgen::generate_with_config(&crate_dir, config).expect("生成绑定");
    let out = crate_dir.join("bindings").join("netroom.h");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    bindings.write_to_file(&out);
    println!("写入 {}", out.display());
}
