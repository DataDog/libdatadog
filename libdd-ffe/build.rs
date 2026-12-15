// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "generate-protobuf")]
    {
        println!("cargo:rerun-if-changed=proto/ufc.proto");
        let mut config = prost_build::Config::new();
        config.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
        config.out_dir("src/rules_based/protobuf");
        config.disable_comments(["."]);
        config.compile_protos(&["proto/ufc.proto"], &["proto"])?;
        let path = "src/rules_based/protobuf/datadog.ffe.flagging.ufc.v1.rs";
        let generated = std::fs::read_to_string(path)?;
        std::fs::write(
            path,
            format!(
                "// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/\n// SPDX-License-Identifier: Apache-2.0\n\n{generated}"
            ),
        )?;
    }
    Ok(())
}
