//! Compiles the interface, and embeds the optional OAuth registrations and, on Windows, the icon and
//! manifest.

use std::{env, fs, path::Path};

fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/main.slint", config).expect("the interface compiles");

    let out = env::var("OUT_DIR").unwrap();
    for name in ["google.desktop.json", "microsoft.client.txt"] {
        println!("cargo:rerun-if-changed={name}");
        let text = fs::read_to_string(name).unwrap_or_default();
        fs::write(Path::new(&out).join(name), text).unwrap();
    }

    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets");
        winresource::WindowsResource::new()
            .set_icon("assets/swiftbox.ico")
            .set_manifest_file("assets/app.manifest")
            .set("ProductName", "swiftbox")
            .set("FileDescription", "swiftbox")
            .compile()
            .unwrap();
    }
}
