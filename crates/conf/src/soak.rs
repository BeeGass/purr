//! One opt-in site policy. A misspelled threshold is a configuration error.

use std::collections::BTreeSet;

use purr_core::soak::Policy;

use crate::ConfError;
use crate::load::Field;
use crate::syntax::Line;

pub(crate) fn read(lines: &[Line], nodes: usize) -> Result<Option<Box<Policy>>, ConfError> {
    let Some(line) = lines.first() else {
        return Ok(None);
    };
    let place = &line.place;
    if lines.len() != 1 {
        return Err(place.error("only one Soak policy may be configured"));
    }
    let mut policy = Policy::default();
    let mut keys = BTreeSet::new();
    for (key, text) in &line.pairs {
        let f = Field { place, key, text };
        let lower = key.to_ascii_lowercase();
        if !keys.insert(lower.clone()) || text.is_empty() {
            return Err(place.error(format!("duplicate or empty {key} in Soak")));
        }
        match lower.as_str() {
            "soak" if !f.flag()? => {
                if line.pairs.len() > 1 {
                    return Err(place.error("Soak=no must be used alone"));
                }
                return Ok(None);
            }
            "soak" => {}
            "sensor" => policy.sensor.clone_from(text),
            "fabric" => policy.fabric.clone_from(text),
            "peers" => policy.peers = f.number()?,
            "rounds" => policy.rounds = f.number()?,
            "memorymib" => policy.memory_mib = u32::try_from(f.mib()?).map_err(|_| f.wrong())?,
            "minfreemib" => policy.free_mib = f.mib()?,
            "maxcelsius" => policy.max_celsius = f.number()?,
            "heatseconds" => policy.heat = f.seconds()?,
            "timeoutseconds" => policy.timeout = f.seconds()?,
            "intervalseconds" => policy.interval = f.seconds()?,
            _ => return Err(place.error(format!("unknown Soak setting {key}"))),
        }
    }
    if !policy.valid() {
        return Err(place.error("Soak needs an absolute Sensor, a Fabric interface and valid bounds (TimeoutSeconds must exceed HeatSeconds)"));
    }
    if usize::from(policy.peers) > nodes {
        return Err(place.error("Soak Peers exceeds the number of configured nodes"));
    }
    Ok(Some(Box::new(policy)))
}

/// A compact policy summary shared by both configuration views.
#[must_use]
pub fn describe(policy: &Policy) -> String {
    format!(
        "yes Fabric={} Sensor={} Peers={} Rounds={} MemoryMiB={} MinFreeMiB={} MaxCelsius={} HeatSeconds={} TimeoutSeconds={} IntervalSeconds={}",
        policy.fabric,
        policy.sensor,
        policy.peers,
        policy.rounds,
        policy.memory_mib,
        policy.free_mib,
        policy.max_celsius,
        policy.heat.secs(),
        policy.timeout.secs(),
        policy.interval.secs()
    )
}
