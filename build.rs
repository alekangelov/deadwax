fn main() {
    slint_build::compile("ui/app.slint").unwrap();
    // The name and picture Windows shows for the program.
    println!("cargo:rerun-if-changed=ui/deadwax.ico");
    if std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        let mut r = winresource::WindowsResource::new();
        r.set_icon("ui/deadwax.ico").set("FileDescription", "Deadwax").set("ProductName", "Deadwax");
        r.compile().unwrap();
    }
}
