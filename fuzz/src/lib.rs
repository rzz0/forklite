//! The fuzz target of forklite.
//!
//! `fuzz_targets/import.rs` hands libFuzzer's input to `import::run`. The
//! target is a function of a library so that it also runs where libFuzzer
//! does not: `cargo test --manifest-path fuzz/Cargo.toml` gives it a few
//! thousand inputs on any system, which shows that the target does not fail
//! on its own account before a fuzzer is pointed at it.

pub mod import;

#[cfg(test)]
mod tests {
    use super::import;
    use forklite::{Db, Options};

    /// SplitMix64, as bytes.
    fn bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                (z ^ (z >> 31)).to_le_bytes()[0]
            })
            .collect()
    }

    #[test]
    fn the_target_takes_bytes_that_mean_nothing() {
        for seed in 0..2_000u64 {
            let len = [0, 1, 2, 9, 64, 500, 4_096][(seed % 7) as usize];
            import::run(&bytes(seed, len));
        }
    }

    #[test]
    fn a_sound_image_with_no_damage_is_imported_and_read() {
        // Kind 1 with nothing after it: the sound image as it is.
        import::run(&[1]);
        let rows: i64 = Db::import_bytes(import::sound_image(), Options::default())
            .expect("the sound image is a database")
            .head()
            .read(|conn| conn.query_row("SELECT count(*) FROM t", [], |row| row.get(0)))
            .expect("the sound image has its table");
        assert_eq!(rows, 120);
    }

    #[test]
    fn damage_is_written_where_the_input_says() {
        let sound = import::sound_image();
        // Three bytes of where, one of what; a tail shorter than four is
        // left out.
        let damaged = import::damaged(&[0, 0, 5, 0xEE, 0, 1, 0, 0xDD, 9]);
        assert_eq!(damaged.len(), sound.len());
        let changed: Vec<usize> = (0..sound.len()).filter(|&at| damaged[at] != sound[at]).collect();
        assert_eq!(changed, [5, 256]);
        assert_eq!((damaged[5], damaged[256]), (0xEE, 0xDD));
    }
}
