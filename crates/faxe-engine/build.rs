use sha2::{Digest, Sha256};
use std::{env, fs, io::Cursor, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=FAXE_PDFIUM_ARCHIVE");
    let (platform, digest) = match env::var("TARGET").unwrap().as_str() {
        "aarch64-apple-darwin" => (
            "mac-arm64",
            "4939bd935ac83ddc09a3a4f038bc43a19cea1660316a3667f26cb07a070e139d",
        ),
        "x86_64-apple-darwin" => (
            "mac-x64",
            "8a5193535b80c7215d8932f6647ae5097465b6dba2811602c21e120c2af112b0",
        ),
        "x86_64-unknown-linux-gnu" => (
            "linux-x64",
            "e1c3ce6e270cb5e0c20816b379ad9f2c1309972697c505f508de92bf5e7d6659",
        ),
        "aarch64-unknown-linux-gnu" => (
            "linux-arm64",
            "8b8818f2ec57d1b213d952ca6d7f0ffeca9d0110487d0e20ad83ba918bc92efa",
        ),
        "x86_64-pc-windows-gnu" | "x86_64-pc-windows-msvc" => (
            "win-x64",
            "9a964261760cff52570aabf038ab346d3a5034dd8b30d0d5fe8861235d356b8b",
        ),
        "aarch64-pc-windows-msvc" => (
            "win-arm64",
            "d394ba61991fb53f4d87f70988035f337d9e73f2bd2c3c1b966df8c43fcabb05",
        ),
        target => panic!("no PDFium artifact configured for {target}"),
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let destination = out.join("pdfium-8125");
    let marker = destination.join(".verified");
    if fs::read_to_string(&marker).ok().as_deref() != Some(digest) {
        let url = format!(
            "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/8125/pdfium-{platform}.tgz"
        );
        println!("cargo:warning=Provisioning PDFium 8125 ({platform})");
        let bytes = if let Some(archive) = env::var_os("FAXE_PDFIUM_ARCHIVE") {
            println!(
                "cargo:rerun-if-changed={}",
                PathBuf::from(&archive).display()
            );
            fs::read(archive).expect("read provided PDFium archive")
        } else {
            ureq::get(&url)
                .call()
                .expect("download PDFium")
                .body_mut()
                .with_config()
                .limit(128 * 1024 * 1024)
                .read_to_vec()
                .expect("read PDFium archive")
        };
        let actual: String = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(actual, digest, "PDFium checksum mismatch");
        fs::create_dir_all(&destination).unwrap();
        tar::Archive::new(flate2::read::GzDecoder::new(Cursor::new(bytes)))
            .unpack(&destination)
            .expect("extract PDFium");
        fs::write(marker, digest).unwrap();
    }
    let library_dir = destination.join(match platform.starts_with("win") {
        true => "bin",
        false => "lib",
    });
    println!("cargo:rustc-env=FAXE_PDFIUM_DIR={}", library_dir.display());
}
