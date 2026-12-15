#[cfg(not(any(
    feature = "monoio-runtime",
    feature = "glommio-runtime",
    feature = "tokio-runtime",
    feature = "per-core"
)))]
compile_error!(
    "Enable at least one feature: per-core, monoio-runtime, glommio-runtime, or tokio-runtime"
);

#[cfg(all(feature = "glommio-runtime", not(target_os = "linux")))]
compile_error!("glommio-runtime requires Linux");

#[cfg(feature = "per-core")]
pub mod per_core;
pub mod server;
