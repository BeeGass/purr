//! Which version of a record is being read or written.
//!
//! Stored records only grow at the end, and postcard has no optional fields: whoever reads an
//! older file says so, and what was added since is left at its default. A step grant can
//! cross versions even after a successful upgrade, because its shepherd lives with the job.

use std::cell::Cell;

use serde::{Deserialize, Deserializer};

/// The version of what is written now. 2 added accounts.
pub const VERSION: u32 = 2;

thread_local! {
    static READING: Cell<u32> = const { Cell::new(VERSION) };
    static STEP_GRANT: Cell<bool> = const { Cell::new(false) };
}

// Restore the surrounding format even if a caller catches a panic during conversion.
fn scoped<T: Copy, R>(cell: &Cell<T>, value: T, run: impl FnOnce() -> R) -> R {
    struct Restore<'a, T: Copy>(&'a Cell<T>, T);
    impl<T: Copy> Drop for Restore<'_, T> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }
    let _restore = Restore(cell, cell.replace(value));
    run()
}

/// Runs `decode` on what was written by this version of the files or an earlier one.
pub fn read_as<T>(version: u32, decode: impl FnOnce() -> T) -> T {
    READING.with(|cell| scoped(cell, version, decode))
}

/// Omit accounting fields only in the direct reply to a step request.
pub(crate) fn omit_from_grant<T>(_: &T) -> bool {
    STEP_GRANT.get()
}

/// The direct step protocol has no controller greeting to negotiate a version. Keep the
/// original layout of both nested records in a grant. The client needs the run and peers.
pub(crate) mod grant {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::STEP_GRANT;

    pub(crate) fn serialize<T: Serialize, S: Serializer>(
        value: &T,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        STEP_GRANT.with(|cell| super::scoped(cell, true, || value.serialize(s)))
    }

    pub(crate) fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        d: D,
    ) -> Result<T, D::Error> {
        super::read_as(1, || T::deserialize(d))
    }
}

/// `deserialize_with` for a field that version 2 added.
pub(crate) fn since_2<'de, T, D>(d: D) -> Result<T, D::Error>
where
    T: Deserialize<'de> + Default,
    D: Deserializer<'de>,
{
    if READING.get() < 2 {
        Ok(T::default())
    } else {
        T::deserialize(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    #[derive(Serialize)]
    struct Old {
        a: u32,
    }

    #[derive(Deserialize, Debug, PartialEq)]
    struct New {
        a: u32,
        #[serde(deserialize_with = "since_2")]
        b: Vec<u32>,
    }

    #[test]
    fn a_field_added_later_is_empty_in_what_is_older() {
        let bytes = postcard::to_stdvec(&Old { a: 7 }).unwrap();
        let read = read_as(1, || postcard::from_bytes::<New>(&bytes));
        assert_eq!(read.ok(), Some(New { a: 7, b: vec![] }));
        // Read as current, the field is missed.
        assert!(postcard::from_bytes::<New>(&bytes).is_err());
    }
}
