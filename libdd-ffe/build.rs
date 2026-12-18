// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(feature = "generate-protobuf")]
    {
        use std::{env, fs, path::PathBuf};

        println!("cargo:rerun-if-changed=proto/ufc.proto");
        // Stage output so unchanged checked-in types retain their mtime and do not
        // trigger unnecessary rebuilds of this crate and its dependents.
        let staging_dir = PathBuf::from(env::var("OUT_DIR")?);
        let mut config = prost_build::Config::new();
        config.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
        config.out_dir(&staging_dir);
        config.disable_comments(["."]);
        config.compile_protos(&["proto/ufc.proto"], &["proto"])?;
        let generated = format!(
            "// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/\n// SPDX-License-Identifier: Apache-2.0\n\n{}",
            fs::read_to_string(staging_dir.join("datadog.ffe.flagging.ufc.v1.rs"))?
        );
        let dest = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?)
            .join("src/rules_based/protobuf/datadog.ffe.flagging.ufc.v1.rs");
        // Windows checkouts may use CRLF while prost emits LF.
        let unchanged = fs::read(&dest).is_ok_and(|existing| {
            existing
                .iter()
                .filter(|&&byte| byte != b'\r')
                .eq(generated.as_bytes().iter().filter(|&&byte| byte != b'\r'))
        });
        if !unchanged {
            fs::write(dest, generated)?;
        }
    }
    Ok(())
}
