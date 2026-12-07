//! Embeds the time at which rustc compiles the calling crate.

use proc_macro::{Literal, TokenStream, TokenTree};
use std::time::{SystemTime, UNIX_EPOCH};

/// Returns the compilation time as seconds since the Unix epoch.
#[proc_macro]
pub fn build_time(_: TokenStream) -> TokenStream {
    let timestamp =
        SystemTime::now().duration_since(UNIX_EPOCH).expect("build clock predates the Unix epoch").as_secs();
    TokenTree::Literal(Literal::u64_suffixed(timestamp)).into()
}
