use super::*;

#[test]
fn libraries_are_read_from_what_ldd_says() {
    let said = "\tlinux-vdso.so.1 (0x00007ffd)\n\
                \tlibgomp.so.1 => /opt/gcc/lib64/libgomp.so.1 (0x00007f1)\n\
                \tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f2)\n\
                \tlibmissing.so => not found\n\
                \t/lib64/ld-linux-x86-64.so.2 (0x00007f3)\n\
                \tlibown.so => /home/u/my libs/libown.so (0x00007f4)\n";
    let excluded: Vec<&str> = EXCLUDE.split(',').collect();
    assert_eq!(
        listed(said, &excluded),
        [
            PathBuf::from("/opt/gcc/lib64/libgomp.so.1"),
            PathBuf::from("/home/u/my libs/libown.so"),
        ]
    );
    assert_eq!(listed(said, &[]).len(), 4);
    // A directory excludes what is in it and not what begins like it.
    assert_eq!(listed("\ta => /library/a.so (0x1)\n", &["/lib"]).len(), 1);
    assert_eq!(
        listed("\tnot a dynamic executable\n", &[]),
        [] as [PathBuf; 0]
    );
}

#[test]
fn compress_chunk_shrinks_compressible_and_falls_back_on_random() {
    let zeros = vec![0_u8; 64 << 10];
    let (msg, used_lz4) = compress_chunk(&zeros);
    assert!(used_lz4);
    match msg {
        ToStep::StdinLz4 { raw_len, data } => {
            assert_eq!(raw_len as usize, zeros.len());
            assert!(data.len() < zeros.len());
            assert_eq!(lz4::decompress_block(&data, raw_len as usize), Ok(zeros));
        }
        other => panic!("expected StdinLz4, got {other:?}"),
    }

    let mut state = 0xDEAD_BEEF_CAFE_BABE_u64;
    let mut random = Vec::new();
    while random.len() < (16 << 10) {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        random.extend_from_slice(&(z ^ (z >> 31)).to_le_bytes());
    }
    let (raw_msg, used_lz4) = compress_chunk(&random);
    assert!(!used_lz4);
    assert_eq!(raw_msg, ToStep::Stdin(random));

    let (empty_msg, used_lz4) = compress_chunk(&[]);
    assert!(!used_lz4);
    assert_eq!(empty_msg, ToStep::Stdin(Vec::new()));
}
