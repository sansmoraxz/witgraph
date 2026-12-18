use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

const GUESTS: [&str; 44] = [
    "echo",
    "configurable",
    "relay",
    "stream-producer",
    "stream-consumer",
    "stream-relay",
    "stream-drain",
    "future-writer",
    "future-reader",
    "mqtt-node",
    "busy-loop",
    "maybe",
    "relay-plus",
    "relay-wide",
    "named-echo",
    "labelled",
    "math",
    "calc",
    "reading-producer",
    "reading-consumer",
    "bytes-consumer",
    "video-source",
    "frame-grayscale",
    "frame-invert",
    "video-sink",
    "edge-detect",
    "edge-detect-webgpu",
    "blob-source",
    "blob-relay",
    "blob-sink",
    "tensor-source",
    "tensor-invert",
    "tensor-copy-invert",
    "tensor-sink",
    "tensor-keep",
    "tensor-edge",
    "future-dropper",
    "tensor-stream-source",
    "tensor-stream-invert",
    "tensor-stream-sink",
    "tensor-stream-edge",
    "camera-source",
    "tensor-future-source",
    "tensor-future-sink",
];

/// A JSON string literal of `s`.
fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The node manifest of guest `name`, built to `<name>.wasm` beside it, and its WIT,
/// encoded, for `<name>.wit.wasm` beside it: its WIT package and every world in it, and
/// the viewers its `viewers.json` names (output port to viewer, for its world).
fn node_manifest(name: &str, guest_dir: &Path) -> (String, Vec<u8>) {
    let wit = guest_dir.join(name).join("wit");
    let mut resolve = wit_parser::Resolve {
        all_features: true,
        ..wit_parser::Resolve::default()
    };
    let (package_id, _) = resolve
        .push_dir(&wit)
        .unwrap_or_else(|e| panic!("failed to read the WIT of {name}: {e:#}"));
    let encoded = wit_component::encode(&resolve, package_id, false)
        .unwrap_or_else(|e| panic!("failed to encode the WIT of {name}: {e:#}"));
    let package = &resolve.packages[package_id];
    let version = package
        .name
        .version
        .as_ref()
        .map(|v| format!("@{v}"))
        .unwrap_or_default();
    let (namespace, pkg) = (&package.name.namespace, &package.name.name);
    let worlds: Vec<String> = package
        .worlds
        .keys()
        .map(|world| format!("{namespace}:{pkg}/{world}{version}"))
        .collect();
    let viewers = match fs::read_to_string(guest_dir.join(name).join("viewers.json")) {
        Ok(hints) => {
            let world = worlds
                .first()
                .unwrap_or_else(|| panic!("{name} has viewers but no world"));
            format!(
                ",\n  \"viewers\": {{ {}: {} }}",
                json_string(world),
                hints.trim()
            )
        }
        Err(_) => String::new(),
    };
    let manifest = format!(
        "{{\n  \"wit\": {},\n  \"wit_source\": {},\n  \"worlds\": [{}],\n  \"component\": {}{viewers}\n}}\n",
        json_string(&format!("{namespace}:{pkg}{version}")),
        json_string(&format!("{name}.wit.wasm")),
        worlds
            .iter()
            .map(|w| json_string(w))
            .collect::<Vec<_>>()
            .join(", "),
        json_string(&format!("{name}.wasm")),
    );
    (manifest, encoded)
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let guest_dir = manifest_dir.join("guests");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    // One target directory for every guest, so the toolchain they share
    // (wit-bindgen and its dependencies) is built once.
    let target_dir = guest_dir.join("target");

    // The guests share one workspace manifest and lockfile (the toolchain
    // versions live there), so changing either rebuilds all of them.
    println!("cargo::rerun-if-changed=guests/Cargo.toml");
    println!("cargo::rerun-if-changed=guests/Cargo.lock");

    for name in GUESTS {
        let crate_dir = guest_dir.join(name);

        // Directories are scanned recursively, so `wit/deps` is covered.
        println!("cargo::rerun-if-changed=guests/{name}/src");
        println!("cargo::rerun-if-changed=guests/{name}/wit");
        println!("cargo::rerun-if-changed=guests/{name}/viewers.json");
        println!("cargo::rerun-if-changed=guests/{name}/Cargo.toml");

        let status = Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
            .args(["build", "--release", "--target", "wasm32-unknown-unknown"])
            .arg("--manifest-path")
            .arg(crate_dir.join("Cargo.toml"))
            // Pinned, because the wasm is read from there below: an inherited
            // `CARGO_TARGET_DIR` would send the build elsewhere.
            .arg("--target-dir")
            .arg(&target_dir)
            // The outer build's flags target the host, not the guest.
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS")
            .status()
            .unwrap_or_else(|e| panic!("failed to build {name} guest: {e}"));
        assert!(status.success(), "cargo build failed for {name} guest");

        let lib_name = format!("{}_guest", name.replace('-', "_"));
        let core_wasm = target_dir
            .join("wasm32-unknown-unknown/release")
            .join(format!("{lib_name}.wasm"));
        let module = fs::read(&core_wasm)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", core_wasm.display()));

        let component = wit_component::ComponentEncoder::default()
            .validate(true)
            .module(&module)
            .unwrap_or_else(|e| panic!("failed to encode {name} module: {e:#}"))
            .encode()
            .unwrap_or_else(|e| panic!("failed to produce {name} component: {e:#}"));

        let wasm_dst = out_dir.join(format!("{name}.wasm"));
        fs::write(&wasm_dst, &component)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", wasm_dst.display()));
        let (manifest, wit) = node_manifest(name, &guest_dir);
        let manifest_dst = out_dir.join(format!("{name}.node.json"));
        fs::write(&manifest_dst, manifest)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", manifest_dst.display()));
        let wit_dst = out_dir.join(format!("{name}.wit.wasm"));
        fs::write(&wit_dst, wit)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", wit_dst.display()));

        println!(
            "cargo::rustc-env={}_WASM={}",
            name.replace('-', "_").to_uppercase(),
            wasm_dst.display()
        );
    }
}
