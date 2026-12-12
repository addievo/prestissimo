# Vendored code

These files are copied unmodified from [snowlark](https://github.com/snowlark-browser/snowlark)
(`crates/snowlark-media/src`), licensed under the Mozilla Public License 2.0, and stay under it:

- `src/cenc.rs`
- `src/fmp4.rs`
- `src/win/playready.rs`
- `src/win/protected_source.rs`

`src/win/mod.rs` keeps snowlark's `ensure_com` (MPL-2.0); `src/win/playready_service.rs` is a
stand-in for the one function the vendored files call from snowlark's service module. Every
file in this crate is under MPL-2.0, including those two; the rest of prestissimo is AGPL-3.0-only.
