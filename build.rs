use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo::rerun-if-changed=packaging/macos/Info.plist");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos")
        || env::var_os("CARGO_FEATURE_OMNI_AUDIO").is_none()
    {
        return;
    }
    // Totality ships a command-line Mach-O, not an .app bundle. Embed the
    // permission prompt in the executable that will actually be installed.
    let plist = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())
        .join("packaging/macos/Info.plist");
    for argument in ["-sectcreate", "__TEXT", "__info_plist"] {
        println!("cargo::rustc-link-arg-bin=tot=-Xlinker");
        println!("cargo::rustc-link-arg-bin=tot={argument}");
    }
    println!("cargo::rustc-link-arg-bin=tot=-Xlinker");
    println!("cargo::rustc-link-arg-bin=tot={}", plist.display());
}
