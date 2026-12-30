//! Which version of a record is being read or written.
//!
//! Stored records only grow at the end, and postcard has no optional fields: whoever reads an
//! older file says so, and what was added since is left at its default. A step grant can
//! cross versions even after a successful upgrade, because its shepherd lives with the job.

use std::cell::Cell;

use serde::{Deserialize, Deserializer};

/// Version 2 added accounting. Version 3 added placement and the event journal.
/// Version 4 added coordinated jobs and resource policies. Version 5
/// adds machine reservations and shared memory pool bindings. Version 6 adds
/// scron crontabs, triggers, node/reservation history spans, suspend causes,
/// Version 6 adds scron crontabs, triggers, node/reservation history spans, suspend causes,
/// extended reservations, accounting resources, and gang/license/over-time fields.
/// Version 7 adds HA epoch fencing, configurable shepherd grace floor, timezone-aware
/// `scrontab` entries, and dynamic node lifecycle records.
pub const VERSION: u32 = 7;

thread_local! {
    static READING: Cell<u32> = const { Cell::new(VERSION) };
    static REPLY: Cell<u32> = const { Cell::new(VERSION) };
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
// GUARDRAIL-ALLOW(API-PUB-MUST-USE): owner=API-DESIGN reason=scoped closure runner may return ()
pub fn read_as<T>(version: u32, decode: impl FnOnce() -> T) -> T {
    READING.with(|cell| scoped(cell, version, decode))
}

/// Encode one supported job-listing or submission response for an older
/// local command. Never use this scope for the store, node orders or feeds.
// GUARDRAIL-ALLOW(API-PUB-MUST-USE): owner=API-DESIGN reason=scoped closure runner may return ()
pub fn reply_as<T>(version: u32, encode: impl FnOnce() -> T) -> T {
    REPLY.with(|cell| scoped(cell, version, encode))
}

pub(crate) fn before_2<T>(_: &T) -> bool {
    STEP_GRANT.get() || REPLY.get() < 2
}
pub(crate) fn before_3<T>(_: &T) -> bool {
    STEP_GRANT.get() || REPLY.get() < 3
}
pub(crate) fn before_4<T>(_: &T) -> bool {
    STEP_GRANT.get() || REPLY.get() < 4
}
pub(crate) fn before_5<T>(_: &T) -> bool {
    STEP_GRANT.get() || REPLY.get() < 5
}
pub(crate) fn before_6<T>(_: &T) -> bool {
    STEP_GRANT.get() || REPLY.get() < 6
}
pub(crate) fn before_7<T>(_: &T) -> bool {
    STEP_GRANT.get() || REPLY.get() < 7
}

/// Omit fields added since version 1 only in the direct reply to a step request.
pub(crate) fn omit_from_grant<T>(_: &T) -> bool {
    STEP_GRANT.get()
}

/// The direct step protocol has no controller greeting to negotiate a version. Keep the
/// original layout of nested records in a grant. The client needs the run and peers.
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

/// Scopes in versions 1 and 2 have a boolean here. In the current format the
/// two plain rules use the same bytes. Older files can never select a predicate.
pub(crate) fn race<'de, D: Deserializer<'de>>(d: D) -> Result<crate::scope::Race, D::Error> {
    if READING.get() < 3 {
        bool::deserialize(d).map(Into::into)
    } else {
        crate::scope::Race::deserialize(d)
    }
}

/// `deserialize_with` for a field added by version 3.
pub(crate) fn since_3<'de, T, D>(d: D) -> Result<T, D::Error>
where
    T: Deserialize<'de> + Default,
    D: Deserializer<'de>,
{
    if READING.get() < 3 {
        Ok(T::default())
    } else {
        T::deserialize(d)
    }
}

/// Fields introduced after the v3 integration snapshot.
pub(crate) fn since_4<'de, T, D>(d: D) -> Result<T, D::Error>
where
    T: Deserialize<'de> + Default,
    D: Deserializer<'de>,
{
    if READING.get() < 4 {
        Ok(T::default())
    } else {
        T::deserialize(d)
    }
}

/// Fields introduced after the format 4 snapshot.
pub(crate) fn since_5<'de, T, D>(d: D) -> Result<T, D::Error>
where
    T: Deserialize<'de> + Default,
    D: Deserializer<'de>,
{
    if READING.get() < 5 {
        Ok(T::default())
    } else {
        T::deserialize(d)
    }
}

/// Fields introduced after the format 5 snapshot.
pub(crate) fn since_6<'de, T, D>(d: D) -> Result<T, D::Error>
where
    T: Deserialize<'de> + Default,
    D: Deserializer<'de>,
{
    if READING.get() < 6 {
        Ok(T::default())
    } else {
        T::deserialize(d)
    }
}

/// Fields introduced after the format 6 snapshot.
pub(crate) fn since_7<'de, T, D>(d: D) -> Result<T, D::Error>
where
    T: Deserialize<'de> + Default,
    D: Deserializer<'de>,
{
    if READING.get() < 7 {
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
