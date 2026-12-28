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
