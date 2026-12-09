fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(all(windows, feature = "desktop"))]
    {
        println!("cargo:rerun-if-changed=Refract.rc");
        println!("cargo:rerun-if-changed=../resources/logo.ico");
        embed_resource::compile_for("Refract.rc", ["refract-native"], embed_resource::NONE)
            .manifest_optional()
            .expect("compile the Refract Windows icon");
    }
}
