//! An opt-in site price schedule. Refuse malformed terms rather than charging a fallback rate.

use purr_core::credits::Market;

use crate::ConfError;
use crate::load::Field;
use crate::syntax::Line;

pub(crate) fn market(lines: &[Line]) -> Result<Option<Market>, ConfError> {
    let Some(line) = lines.first() else {
        return Ok(None);
    };
    if let Some(second) = lines.get(1) {
        return Err(second.place.error("Credits is configured twice"));
    }
    let place = &line.place;
    let mut market = Market {
        allowance: 0,
        cpu: 0,
        gpu: 0,
        hours: (0, 0),
        percent: 0,
    };
    for (i, (key, text)) in line.pairs.iter().enumerate() {
        if line.pairs[..i]
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(key))
        {
            return Err(place.error(format!("{key} appears twice on the Credits line")));
        }
        let field = Field { place, key, text };
        match key.to_ascii_lowercase().as_str() {
            "credits" => market.allowance = field.number()?,
            "cpurate" => market.cpu = field.number()?,
            "gpurate" => market.gpu = field.number()?,
            "cheappercent" => market.percent = field.number()?,
            "cheaphoursutc" => {
                let (a, b) = text.split_once('-').ok_or_else(|| field.wrong())?;
                let a = a.parse::<u8>().map_err(|_| field.wrong())?;
                let b = b.parse::<u8>().map_err(|_| field.wrong())?;
                if a >= 24 || b > 24 || a == b || (a == 0 && b == 24) {
                    return Err(field.wrong());
                }
                market.hours = (a, b);
            }
            _ => return Err(place.error(format!("unknown setting {key} in Credits"))),
        }
    }
    if market.allowance == 0
        || market.cpu == 0
        || market.gpu == 0
        || market.hours == (0, 0)
        || !(1..100).contains(&market.percent)
    {
        return Err(place.error("Credits requires a positive allowance, CpuRate and GpuRate, CheapHoursUTC=start-end and CheapPercent from 1 to 99"));
    }
    Ok(Some(market))
}
