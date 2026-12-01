// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0

//! 编译 contract/lifecycle/lifecycle.proto。使用随包分发的 protoc，构建机不必另装。

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = "../../contract/lifecycle";
    // SAFETY: 构建脚本单线程运行，设置环境变量不会与其他线程竞争
    unsafe { std::env::set_var("PROTOC", protoc_bin_vendored::protoc_bin_path()?) };
    let include = protoc_bin_vendored::include_path()?;
    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&[std::path::PathBuf::from(format!("{dir}/lifecycle.proto"))], &[std::path::PathBuf::from(dir), include])?;
    println!("cargo:rerun-if-changed={dir}/lifecycle.proto");
    Ok(())
}
