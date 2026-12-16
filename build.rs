fn main() {
    // "fluent" follows the light or dark scheme of the desktop.
    // Debug info lets the tests find the elements.
    let debug = std::env::var("PROFILE").is_ok_and(|profile| profile == "debug");
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into()).with_debug_info(debug);
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint build failed");
}
