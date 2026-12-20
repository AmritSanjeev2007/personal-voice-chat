//! Embeds the icon and the details shown in the file's Properties window.

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    winresource::WindowsResource::new()
        .set_icon("assets/icon.ico")
        .set("ProductName", "Voice Chat")
        .set("FileDescription", "Voice Chat")
        .set("OriginalFilename", "Voice Chat.exe")
        .compile()
        .expect("could not embed Windows resources");
}
