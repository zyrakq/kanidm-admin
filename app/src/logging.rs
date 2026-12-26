const DEFAULT_FILTER: &str = "info,tracing::span=warn,swc_ecma_codegen=off";

pub fn init() {
    std::env::set_var(
        "RUST_LOG",
        std::env::var("RUST_LOG").unwrap_or_else(|_| DEFAULT_FILTER.to_string()),
    );
    // env_logger 0.11 directly (pretty_env_logger pinned env_logger 0.10,
    // which pulled the now-unmaintained humantime crate into the lockfile).
    env_logger::init();
}
