fn main() {
    #[cfg(all(windows, feature = "desktop"))]
    {
        println!("cargo:rerun-if-changed=Refract.rc");
        println!("cargo:rerun-if-changed=../resources/logo.ico");
        embed_resource::compile_for("Refract.rc", ["refract-native"], embed_resource::NONE)
            .manifest_optional()
            .expect("compile the Refract Windows icon");
    }

    #[cfg(feature = "latex-syntax")]
    {
        const GENERATED: &str = "latex-syntax/generated";
        println!("cargo:rerun-if-changed={GENERATED}/parser.c");
        println!("cargo:rerun-if-changed={GENERATED}/tree_sitter/parser.h");
        cc::Build::new()
            .include(GENERATED)
            .file(format!("{GENERATED}/parser.c"))
            .warnings(false)
            .compile("refract_latex");
    }
}
