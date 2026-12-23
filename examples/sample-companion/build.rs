//! Embeds the user interface and remembers which version of the source code this is.

fn main() {
    adjkit_build::emit_build_info("../..");
    adjkit_build::embed_ui("ui");
}
