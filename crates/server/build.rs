use std::env;
use std::fs;
use std::path::PathBuf;

const DOC_SOURCES: &[(&str, &str, &str)] = &[
    (
        "DOCS_INDEX_MD",
        "docs/README.md",
        "# Tandem documentation\n\nSee https://github.com/laulauland/tandem for full documentation.\n",
    ),
    (
        "DOCS_SELF_HOSTING_MD",
        "docs/self-hosting.md",
        "# Self-host Tandem\n\nSee https://github.com/laulauland/tandem/blob/main/docs/self-hosting.md for full documentation.\n",
    ),
    (
        "DOCS_CI_MD",
        "docs/ci.md",
        "# CI and sparse checkouts\n\nSee https://github.com/laulauland/tandem/blob/main/docs/ci.md for full documentation.\n",
    ),
    (
        "DOCS_OPERATIONS_MD",
        "docs/operations.md",
        "# Deployment and recovery\n\nSee https://github.com/laulauland/tandem/blob/main/docs/operations.md for full documentation.\n",
    ),
    (
        "DOCS_AGENT_IMAGES_MD",
        "docs/images/README.md",
        "# Prepare an agent container\n\nSee https://github.com/laulauland/tandem/blob/main/docs/images/README.md for full documentation.\n",
    ),
    (
        "DOCS_SDK_MD",
        "packages/sdk-ts/README.md",
        "# @tandem/sdk\n\nSee https://github.com/laulauland/tandem/blob/main/packages/sdk-ts/README.md for full documentation.\n",
    ),
    (
        "DOCS_ARCHITECTURE_MD",
        "ARCHITECTURE.md",
        "# Architecture\n\nSee https://github.com/laulauland/tandem/blob/main/ARCHITECTURE.md for full documentation.\n",
    ),
];

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set"));
    let repo_root = manifest_dir.join("../..");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set"));
    let docs_out = out_dir.join("docs");
    fs::create_dir_all(&docs_out).expect("create OUT_DIR/docs");

    let mut generated = String::new();
    for (const_name, rel_path, fallback) in DOC_SOURCES {
        let src_path = repo_root.join(rel_path);
        let content = if src_path.is_file() {
            println!("cargo:rerun-if-changed={}", src_path.display());
            fs::read_to_string(&src_path)
                .unwrap_or_else(|err| panic!("failed to read {}: {err}", src_path.display()))
        } else {
            (*fallback).to_string()
        };

        let out_file = docs_out.join(format!("{const_name}.md"));
        fs::write(&out_file, content)
            .unwrap_or_else(|err| panic!("failed to write {}: {err}", out_file.display()));

        generated.push_str(&format!(
            "pub const {const_name}: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/docs/{const_name}.md\"));\n"
        ));
    }

    fs::write(out_dir.join("docs_sources.rs"), generated).expect("write docs_sources.rs");
}
