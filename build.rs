fn main() {
    // Embeds the icons and the manifest (assets/quickpods.rc) into the executable.
    embed_resource::compile("assets/quickpods.rc", embed_resource::NONE)
        .manifest_optional()
        .unwrap();
}
