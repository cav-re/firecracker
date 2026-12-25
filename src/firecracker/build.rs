// Copyright 2020 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::Path;
use std::process::Command;

const ADVANCED_BINARY_FILTER_FILE_NAME: &str = "seccomp_filter.bpf";

const JSON_DIR: &str = "../../resources/seccomp";
const SECCOMPILER_SRC_DIR: &str = "../seccompiler/src";

/// The number of commits the Cav series adds on top of the upstream release
/// (CAV.md).
const CAV_COMMITS: u32 = 22;

/// The format of the saved state this build writes and reads (CAV.md).
const SNAPSHOT_FORMAT: u32 = 2;

// This script is run on every modification in the target-specific JSON file in `resources/seccomp`.
// It compiles the JSON seccomp policies into a serializable BPF format, using seccompiler-bin.
// The generated binary code will get included in Firecracker's code, at compile-time.
fn main() {
    // Target triple
    let target = std::env::var("TARGET").expect("Missing target.");
    let debug: bool = std::env::var("DEBUG")
        .expect("Missing debug.")
        .parse()
        .expect("Invalid env variable DEBUG");
    let out_dir = std::env::var("OUT_DIR").expect("Missing build-level OUT_DIR.");
    // Target arch (x86_64 / aarch64)
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").expect("Missing target arch.");

    let seccomp_json_path = format!("{}/{}.json", JSON_DIR, target);
    // If the current target doesn't have a default filter, or if we're building a debug binary,
    // use a default, empty filter.
    // This is to make sure that Firecracker builds even with libc toolchains for which we don't
    // provide a default filter. For example, GNU libc.
    let seccomp_json_path = if debug {
        println!(
            "cargo:warning=Using empty default seccomp policy for debug builds: \
             `resources/seccomp/unimplemented.json`."
        );
        format!("{}/unimplemented.json", JSON_DIR)
    } else if !Path::new(&seccomp_json_path).exists() {
        println!(
            "cargo:warning=No default seccomp policy for target: {}. Defaulting to \
             `resources/seccomp/unimplemented.json`.",
            target
        );
        format!("{}/unimplemented.json", JSON_DIR)
    } else {
        seccomp_json_path
    };

    // Retrigger the build script if the JSON file has changed.
    // let json_path = json_path.to_str().expect("Invalid bytes");
    println!("cargo:rerun-if-changed={}", seccomp_json_path);
    // Also retrigger the build script on any seccompiler source code change.
    println!("cargo:rerun-if-changed={}", SECCOMPILER_SRC_DIR);

    let out_path = format!("{}/{}", out_dir, ADVANCED_BINARY_FILTER_FILE_NAME);
    seccompiler::compile_bpf(&seccomp_json_path, &target_arch, &out_path, false, false)
        .expect("Cannot compile seccomp filters");

    // The version names the series this build carries, FC_EXTRA_VERSION if it
    // is set and otherwise the Cav series, the commit it was built from and
    // its snapshot format.
    println!("cargo:rerun-if-env-changed=FC_EXTRA_VERSION");
    let extra_version = std::env::var("FC_EXTRA_VERSION").unwrap_or_else(|_| {
        format!(
            "burrow.{CAV_COMMITS}+{}.snapshot.{SNAPSHOT_FORMAT}",
            cav_commit()
        )
    });
    println!("cargo:rustc-env=FC_EXTRA_VERSION={extra_version}");
}

/// The first 8 hex digits of the commit this source was taken from: written
/// into `cav-commit` by `git archive` (export-subst), and otherwise asked of
/// the git checkout the build runs in.
fn cav_commit() -> String {
    println!("cargo:rerun-if-changed=cav-commit");
    let archived = std::fs::read_to_string("cav-commit").expect("cav-commit is missing");
    let commit = match archived.trim() {
        placeholder if placeholder.starts_with("$Format") => {
            let git = |args: &[&str]| {
                Command::new("git")
                    .args(args)
                    .output()
                    .ok()
                    .filter(|out| out.status.success())
                    .map(|out| String::from_utf8(out.stdout).unwrap().trim().to_owned())
                    .expect(
                        "the source is neither a git archive nor a git checkout: set \
                         FC_EXTRA_VERSION",
                    )
            };
            println!(
                "cargo:rerun-if-changed={}",
                git(&[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "logs/HEAD"
                ])
            );
            git(&["rev-parse", "HEAD"])
        }
        commit => commit.to_owned(),
    };
    commit[..8].to_owned()
}
