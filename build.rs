//! Restores the icon assets from their compact text representation
//! (`assets/*.gz.b64`) into OUT_DIR before compiling the application.

use std::fs;
use std::io::Read;
use std::path::PathBuf;

fn decode_base64(s: &str) -> Vec<u8> {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0u32;
    for c in s.bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        let v = TABLE.iter().position(|&x| x == c).expect("valid base64") as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    out
}

fn restore(name: &str, out_dir: &PathBuf) -> Vec<u8> {
    let encoded = fs::read_to_string(format!("assets/{name}.gz.b64"))
        .unwrap_or_else(|e| panic!("missing asset {name}.gz.b64: {e}"));
    let gz = decode_base64(encoded.trim());
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(gz.as_slice())
        .read_to_end(&mut raw)
        .unwrap_or_else(|e| panic!("corrupt asset {name}: {e}"));
    fs::write(out_dir.join(name), &raw).expect("write decoded asset");
    raw
}

fn const_bytes(name: &str, bytes: &[u8]) -> String {
    let mut s = format!("pub const {name}: &[u8] = &[\n");
    for chunk in bytes.chunks(16) {
        s.push_str("    ");
        for b in chunk {
            s.push_str(&format!("{b}, "));
        }
        s.push('\n');
    }
    s.push_str("];\n");
    s
}

fn main() {
    println!("cargo:rerun-if-changed=assets");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let icons = out_dir.join("icons");
    fs::create_dir_all(&icons).expect("create icons dir");

    let ico = restore("icon.ico", &icons);
    let png = restore("icon_256.png", &icons);
    let rgba64 = restore("icon_64.rgba", &icons);
    let rgba256 = restore("icon_256.rgba", &icons);
    assert!(!ico.is_empty() && !png.is_empty() && !rgba64.is_empty() && !rgba256.is_empty());

    let generated = format!(
        "{}{}",
        const_bytes("ICON_64", &rgba64),
        const_bytes("ICON_256", &rgba256)
    );
    fs::write(out_dir.join("icon_data.rs"), generated).expect("write icon_data.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").map(|v| v == "windows").unwrap_or(false) {
        let mut res = winresource::WindowsResource::new();
        res.set_icon(icons.join("icon.ico").to_str().expect("icon path"));
        res.set("ProductName", "FlexClipboard");
        res.set("FileDescription", "FlexClipboard");
        if let Err(e) = res.compile() {
            println!("cargo:warning=icon resource failed: {e}");
        }
    }
}
