// Zero-dependency Rust build script: link libX11 and libXfixes for au-bar & au-clip.
fn main() {
    println!("cargo:rustc-link-lib=X11");
    println!("cargo:rustc-link-lib=Xfixes");
}
