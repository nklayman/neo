pub use neo_wasm::{
    neo_playground_compile, neo_playground_create, neo_playground_destroy,
    neo_playground_free_string, neo_playground_lsp_message,
};

fn main() {
    std::hint::black_box((
        neo_playground_create as *const (),
        neo_playground_destroy as *const (),
        neo_playground_lsp_message as *const (),
        neo_playground_compile as *const (),
        neo_playground_free_string as *const (),
    ));
}
