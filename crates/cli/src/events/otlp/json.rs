//! The pieces that traces and metrics share, in the JSON form of OTLP. It writes 64-bit
//! numbers as strings and ids in hexadecimal.

use std::fmt::Display;

use purr_core::time::Time;

use crate::json::Json;

/// Nanoseconds since 1970.
pub(super) fn nanos(time: Time) -> String {
    time.0.max(0).saturating_mul(1_000_000).to_string()
}

fn attribute(j: &mut Json, key: &str, kind: &str, value: impl FnOnce(&mut Json, &str)) {
    j.obj("", |j| {
        j.str("key", key);
        j.obj("value", |j| value(j, kind));
    });
}

pub(super) fn text(j: &mut Json, key: &str, value: &str) {
    attribute(j, key, "stringValue", |j, kind| j.str(kind, value));
}

pub(super) fn int(j: &mut Json, key: &str, value: impl Display) {
    attribute(j, key, "intValue", |j, kind| {
        j.str(kind, &value.to_string());
    });
}

pub(super) fn double(j: &mut Json, key: &str, value: f64) {
    attribute(j, key, "doubleValue", |j, kind| j.raw(kind, value));
}

/// What says whose data it is.
pub(super) fn resource(j: &mut Json, cluster: &str) {
    j.obj("resource", |j| {
        j.arr("attributes", |j| {
            text(j, "service.name", "purr");
            text(j, "purr.cluster", cluster);
        });
    });
}

pub(super) fn scope(j: &mut Json) {
    j.obj("scope", |j| {
        j.str("name", "purr");
        j.str("version", env!("CARGO_PKG_VERSION"));
    });
}

/// FNV-1a: ids of traces and spans have to come out the same every time, so that what is sent
/// twice is taken for the same, and to be different for different jobs.
pub(super) fn hash(seed: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(seed ^ 0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}
