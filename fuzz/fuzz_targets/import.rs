//! `Db::import_bytes` on bytes from outside. See `src/import.rs`.

#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| forklite_fuzz::import::run(data));
