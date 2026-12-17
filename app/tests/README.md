# Test modules

Each `tests/proxy_<name>/mod.rs` is a unit-test module of the app crate, generated into
`proxy::<name>_integration` by `build.rs`; adding the directory is all a feature needs, nothing in `src/`
has to change. Helpers come from `super::integration`. This file keeps the directory present, so
`build.rs` always watches it.
