use embed_manifest::{embed_manifest, manifest::DpiAwareness, new_manifest};

fn main() {
    embed_manifest(new_manifest("Pebble").dpi_awareness(DpiAwareness::PerMonitorV2))
        .expect("unable to embed the application manifest");
    embed_resource::compile("pebble.rc", embed_resource::NONE)
        .manifest_optional()
        .expect("unable to embed the application icon");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=pebble.rc");
    println!("cargo:rerun-if-changed=assets/pebble.ico");
}
