use std::collections::BTreeMap;
use std::io::Write;

use base64::Engine;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;

// Keep the existing reproducible JS bundle as the source. Embed only the
// independently compressed bytes and their byte ranges in the executable.
fn pack_editor() -> std::io::Result<()> {
    const SOURCE: &str = "assets/vendor/workbench/workbench.gz";
    println!("cargo:rerun-if-changed={SOURCE}");
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let raw = std::fs::read(SOURCE)?;
    let files: BTreeMap<String, String> = serde_json::from_reader(GzDecoder::new(raw.as_slice()))?;
    let mut bytes = Vec::new();
    let mut index = BTreeMap::new();
    for (name, encoded) in files {
        let start = bytes.len();
        let data = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("invalid workbench asset");
        let mut encoder = GzEncoder::new(&mut bytes, Compression::default());
        encoder.write_all(&data)?;
        encoder.finish()?;
        index.insert(name, (start, bytes.len()));
    }
    std::fs::write(out.join("editor.bin"), bytes)?;
    std::fs::write(out.join("editor.json"), serde_json::to_vec(&index)?)
}

fn main() {
    pack_editor().expect("pack embedded workbench");
    println!("cargo:rerun-if-changed=assets/arcnix.ico");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/arcnix.ico")
            .set("ProductName", "Arcnix")
            .set("FileDescription", "Arcnix Server Workbench")
            .compile()
            .expect("compile Arcnix application icon resource");
    }
}
