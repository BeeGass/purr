#![forbid(unsafe_code)]
//! Layout pins, auto-trait locks, and adversarial damaged-store rejection tests for `purr-store`.

use core::mem::size_of;
use std::fs;

use purr_store::{Options, Store, StoreError};

const fn assert_send_sync_unpin<T: Send + Sync + Unpin>() {}

const _: () = {
    assert_send_sync_unpin::<StoreError>();
    assert_send_sync_unpin::<Options>();
    assert!(size_of::<StoreError>() <= 64);
    assert!(size_of::<Options>() <= 16);
};

#[test]
fn store_rejects_truncated_and_corrupted_log_without_panicking() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Open cleanly to create expected directory layout, then close.
    {
        let (store, _state) =
            Store::open(dir.path(), Options::default(), || {}).expect("open clean store");
        drop(store);
    }

    // Corrupt every log file with truncated hostile bytes; reopen must return typed Err.
    let mut found_log = false;
    for entry in fs::read_dir(dir.path()).expect("read_dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("log") {
            fs::write(&path, [0xff_u8; 7]).expect("write truncated hostile bytes");
            found_log = true;
        }
    }
    assert!(found_log, "expected at least one WAL or history .log file");
    let reopened = Store::open(dir.path(), Options::default(), || {});
    assert!(
        matches!(reopened, Err(StoreError::Damaged { .. })),
        "expected typed StoreError::Damaged, got {reopened:?}"
    );
}
