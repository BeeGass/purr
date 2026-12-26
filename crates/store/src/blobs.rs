//! Scripts and environments, stored once for each distinct content.
//!
//! A blob is named by the 128-bit SipHash-2-4 of its content under a random key kept in the
//! store, so nobody can make up content that shares the name of someone else's blob. A name
//! that is already known is reused only after comparing the bytes; if they differ, by chance
//! or otherwise, the next name is tried with a counter mixed into the key.

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use purr_core::ids::BlobId;

use crate::format::OpenFile;

#[derive(Clone, Debug)]
pub(crate) enum Source {
    /// Not written yet.
    Memory(Arc<[u8]>),
    /// At this position of a file. The handle keeps a replaced file readable.
    Disk(Arc<OpenFile>, u64),
}

/// Where the content of a blob is.
#[derive(Clone, Debug)]
pub(crate) struct Place {
    pub source: Source,
    pub len: u32,
    pub crc: u32,
    /// When it was last put, counted in calls of `maybe_snapshot`; zero if found on disk.
    pub epoch: u64,
}

impl Place {
    pub(crate) fn new(source: Source, content: &[u8]) -> Self {
        Self {
            source,
            len: content.len() as u32,
            crc: crc32c::crc32c(content),
            epoch: 0,
        }
    }

    pub(crate) fn read(&self) -> io::Result<Vec<u8>> {
        match &self.source {
            Source::Memory(bytes) => Ok(bytes.to_vec()),
            Source::Disk(file, at) => {
                let mut bytes = vec![0; self.len as usize];
                let read = file.file.read_exact_at(&mut bytes, *at);
                if read.is_err() || crc32c::crc32c(&bytes) != self.crc {
                    let what = format!("{} is damaged at offset {at}", file.path.display());
                    return Err(io::Error::new(io::ErrorKind::InvalidData, what));
                }
                Ok(bytes)
            }
        }
    }
}

pub(crate) type Blobs = Mutex<HashMap<BlobId, Place>>;

/// Locks, ignoring poisoning: everything behind these locks changes in single steps.
pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The name to try for `content` after `attempt` names turned out to be taken.
pub(crate) fn name(key: [u64; 2], content: &[u8], attempt: u64) -> BlobId {
    BlobId(siphash([key[0] ^ attempt, key[1]], content))
}

/// SipHash-2-4 with 128 bits of output.
fn siphash(key: [u64; 2], data: &[u8]) -> [u8; 16] {
    fn rounds(v: &mut [u64; 4], count: u32) {
        let [v0, v1, v2, v3] = v;
        for _ in 0..count {
            *v0 = v0.wrapping_add(*v1);
            *v1 = v1.rotate_left(13) ^ *v0;
            *v0 = v0.rotate_left(32);
            *v2 = v2.wrapping_add(*v3);
            *v3 = v3.rotate_left(16) ^ *v2;
            *v0 = v0.wrapping_add(*v3);
            *v3 = v3.rotate_left(21) ^ *v0;
            *v2 = v2.wrapping_add(*v1);
            *v1 = v1.rotate_left(17) ^ *v2;
            *v2 = v2.rotate_left(32);
        }
    }
    let mut v = [
        key[0] ^ 0x736f_6d65_7073_6575,
        key[1] ^ 0x646f_7261_6e64_6f6d ^ 0xee,
        key[0] ^ 0x6c79_6765_6e65_7261,
        key[1] ^ 0x7465_6462_7974_6573,
    ];
    let (words, tail) = data.as_chunks::<8>();
    let mut last = [0; 8];
    last[..tail.len()].copy_from_slice(tail);
    last[7] = data.len() as u8;
    for word in words.iter().chain([&last]) {
        let m = u64::from_le_bytes(*word);
        v[3] ^= m;
        rounds(&mut v, 2);
        v[0] ^= m;
    }
    let mut out = [0; 16];
    v[2] ^= 0xee;
    rounds(&mut v, 4);
    out[..8].copy_from_slice(&(v[0] ^ v[1] ^ v[2] ^ v[3]).to_le_bytes());
    v[1] ^= 0xdd;
    rounds(&mut v, 4);
    out[8..].copy_from_slice(&(v[0] ^ v[1] ^ v[2] ^ v[3]).to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siphash_agrees_with_openssl() {
        // openssl mac -macopt hexkey:000102030405060708090a0b0c0d0e0f -in <0, 1, ...> SIPHASH
        let expected = [
            (0, 0xa381_7f04_ba25_a8e6_6df6_7214_c755_0293_u128),
            (1, 0xda87_c1d8_6b99_af44_3476_5911_9b22_fc45),
            (7, 0xa1f1_ebbe_d8db_c153_c0b8_4aa6_1ff0_8239),
            (8, 0x3b62_a9ba_6258_f561_0f83_e264_f314_97b4),
            (9, 0x2644_9906_0ad9_baab_c47f_8b02_bb6d_71ed),
            (15, 0x5493_e999_33b0_a811_7e08_ec0f_97cf_c3d9),
            (16, 0x6ee2_a4ca_67b0_54bb_fd33_15bf_8523_0577),
            (63, 0x5150_d177_2f50_834a_503e_069a_973f_bd7c),
        ];
        let key = [0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908];
        for (len, hash) in expected {
            let data: Vec<u8> = (0..len).collect();
            assert_eq!(
                u128::from_be_bytes(siphash(key, &data)),
                hash,
                "{len} bytes"
            );
        }
    }

    #[test]
    fn a_name_depends_on_key_content_and_attempt() {
        let names = [
            name([1, 2], b"abc", 0),
            name([1, 3], b"abc", 0),
            name([1, 2], b"abd", 0),
            name([1, 2], b"abc", 1),
        ];
        for (i, a) in names.iter().enumerate() {
            assert!(names[i + 1..].iter().all(|b| a != b));
        }
    }
}
