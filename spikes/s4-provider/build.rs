// Copyright 2026 成都商盟互动科技有限公司
// SPDX-License-Identifier: Apache-2.0
//
// 直接编译契约仓库里的生命周期接口文件，不复制一份，保证与契约一致。

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let proto_dir = "../../../fuheng-contract/lifecycle";
    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&[format!("{proto_dir}/lifecycle.proto")], &[proto_dir.to_string(), "/usr/include".into()])?;
    println!("cargo:rerun-if-changed={proto_dir}/lifecycle.proto");
    Ok(())
}
