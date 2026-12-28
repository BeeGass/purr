//! Tenant configuration is deliberately strict and opt-in.

use crate::ConfError;
use crate::load::Field;
use crate::syntax::Line;
use purr_core::cluster::ClusterConfig;
use purr_core::tenant::{CredentialWithdrawal, Policy};
use std::collections::BTreeSet;

pub(crate) fn apply(cfg: &mut ClusterConfig, lines: &[Line]) -> Result<(), ConfError> {
    for line in lines {
        let place = &line.place;
        let mut p = Policy {
            name: String::new(),
            partition: String::new(),
            domain: String::new(),
            root: String::new(),
            runtime: String::new(),
            ca_cert: String::new(),
            ca_key: String::new(),
            openssl: "/usr/bin/openssl".into(),
            program: String::new(),
            fabric: None,
            first: 0,
            count: 0,
            seconds: 86_400,
            withdrawal: None,
        };
        let mut seen = BTreeSet::new();
        let mut revoker_program: Option<String> = None;
        let mut revoker_timeout: Option<u16> = None;
        let mut revoker_fail_closed: Option<bool> = None;
        for (key, text) in &line.pairs {
            let lower = key.to_ascii_lowercase();
            let f = Field { place, key, text };
            if text.is_empty() || !seen.insert(lower.clone()) {
                return Err(place.error(format!("empty or duplicate {key} in Tenant")));
            }
            match lower.as_str() {
                "tenant" => p.name.clone_from(text),
                "partition" => p.partition.clone_from(text),
                "trustdomain" => p.domain.clone_from(text),
                "root" => p.root.clone_from(text),
                "runtime" => p.runtime.clone_from(text),
                "cacert" => p.ca_cert.clone_from(text),
                "cakey" => p.ca_key.clone_from(text),
                "openssl" => p.openssl.clone_from(text),
                "program" => p.program.clone_from(text),
                "fabric" if p.fabric.is_none() => {
                    // Fabric gateway names share `purr_core::tenant::name` (`[a-zA-Z0-9-]`,
                    // max 63, no edge `-`), the strict common subset of `equipment::name`
                    // and SPIFFE/Policy name validation.
                    p.fabric = Some(text.clone());
                }
                "pkey" if p.fabric.is_none() => {
                    // Numeric or hex PKey values must fall inside IBTA 15-bit range
                    // `0x0001..=0x7fff`; symbolic names (e.g. `lab-network`) remain
                    // validated via `purr_core::tenant::name` in `Policy::valid()`.
                    let looks_numeric = text.starts_with("0x")
                        || text.starts_with("0X")
                        || text.bytes().all(|b| b.is_ascii_digit());
                    if looks_numeric {
                        purr_core::tenant::PKeyValue::parse(text)
                            .map_err(|e| place.error(format!("invalid PKey {text}: {e}")))?;
                    }
                    p.fabric = Some(text.clone());
                }
                "uidbase" => p.first = f.number()?,
                "uidcount" => p.count = f.number()?,
                "leaseseconds" => {
                    p.seconds = u32::try_from(f.seconds()?.secs()).map_err(|_| f.wrong())?;
                }
                "revokerprogram" => revoker_program = Some(text.clone()),
                "revokertimeout" => {
                    revoker_timeout =
                        Some(u16::try_from(f.seconds()?.secs()).map_err(|_| f.wrong())?);
                }
                "revokerfailclosed" => revoker_fail_closed = Some(f.flag()?),
                _ => return Err(place.error(format!("unknown Tenant setting {key}"))),
            }
        }
        match revoker_program {
            Some(program) => {
                p.withdrawal = Some(CredentialWithdrawal {
                    program,
                    timeout_seconds: revoker_timeout.unwrap_or(5),
                    fail_closed: revoker_fail_closed.unwrap_or(true),
                });
            }
            None if revoker_timeout.is_some() || revoker_fail_closed.is_some() => {
                return Err(place.error(
                    "RevokerTimeout and RevokerFailClosed require RevokerProgram in Tenant",
                ));
            }
            None => {}
        }
        if !p.valid() {
            return Err(place.error("invalid or incomplete Tenant policy"));
        }
        let part = cfg
            .partitions
            .iter()
            .find(|part| part.name == p.partition)
            .ok_or_else(|| place.error("Tenant requires a configured partition"))?;
        if !part.exclusive || part.sharing.lend || part.sharing.spare {
            return Err(
                place.error("Tenant requires OverSubscribe=EXCLUSIVE without lending or guests")
            );
        }
        if cfg
            .params
            .node
            .hardware
            .iter()
            .any(|h| h.partition == part.name)
        {
            return Err(place.error("tenant partitions cannot contain managed hardware profiles"));
        }
        for old in &cfg.params.node.tenants {
            if old.name == p.name
                || old.partition == p.partition
                || old.first < p.first.saturating_add(p.count)
                    && p.first < old.first.saturating_add(old.count)
            {
                return Err(place.error("Tenant names, partitions and uid ranges must be disjoint"));
            }
        }
        cfg.params.node.tenants.push(p);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn pkey_validates_numeric_range_and_allows_symbolic_alias()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = "NodeName=n\nPartitionName=lab Nodes=n OverSubscribe=EXCLUSIVE\n";
        let line = "Tenant=dev Partition=lab TrustDomain=lab.example Root=/image Runtime=/run/t UIDBase=200000 UIDCount=2 CACert=/ca CAKey=/key Program=/prog";
        let check = |extra: &str| -> Result<bool, std::io::Error> {
            let dir = tempfile::tempdir()?;
            std::fs::write(dir.path().join("slurm.conf"), base)?;
            std::fs::write(
                dir.path().join("purr.conf"),
                format!("RequireTenant=no\n{line} {extra}\n"),
            )?;
            Ok(crate::load(&dir.path().join("slurm.conf")).is_ok())
        };
        assert!(check("PKey=lab-network")?);
        assert!(check("PKey=0x0001")?);
        assert!(check("PKey=0x7fff")?);
        assert!(check("PKey=42")?);
        for bad in [
            "PKey=0x0000",
            "PKey=0x8000",
            "PKey=0xffff",
            "PKey=0x10000",
            "PKey=0",
            "PKey=32768",
            "PKey=0xzzzz",
            "Fabric=bad_name",
            "Fabric=bad.name",
            "Fabric=-edge",
            "Fabric=edge-",
        ] {
            assert!(!check(bad)?, "expected error for {bad}");
        }
        Ok(())
    }

    #[test]
    fn revoker_settings_parse_defaults_bounds_and_require_program()
    -> Result<(), Box<dyn std::error::Error>> {
        use purr_core::tenant::CredentialWithdrawal;

        let base = "NodeName=n\nPartitionName=lab Nodes=n OverSubscribe=EXCLUSIVE\n";
        let line = "Tenant=dev Partition=lab TrustDomain=lab.example Root=/image Runtime=/run/t UIDBase=200000 UIDCount=2 CACert=/ca CAKey=/key Program=/prog";
        let load = |extra: &str| -> Result<crate::Loaded, Box<dyn std::error::Error>> {
            let dir = tempfile::tempdir()?;
            std::fs::write(dir.path().join("slurm.conf"), base)?;
            std::fs::write(
                dir.path().join("purr.conf"),
                format!("RequireTenant=no\n{line} {extra}\n"),
            )?;
            Ok(crate::load(&dir.path().join("slurm.conf"))?)
        };

        assert_eq!(load("")?.cluster.params.node.tenants[0].withdrawal, None);
        assert_eq!(
            load("RevokerProgram=/usr/libexec/revoker")?
                .cluster
                .params
                .node
                .tenants[0]
                .withdrawal,
            Some(CredentialWithdrawal {
                program: "/usr/libexec/revoker".into(),
                timeout_seconds: 5,
                fail_closed: true,
            })
        );
        assert_eq!(
            load("RevokerProgram=/usr/libexec/revoker RevokerTimeout=1 RevokerFailClosed=no")?
                .cluster
                .params
                .node
                .tenants[0]
                .withdrawal,
            Some(CredentialWithdrawal {
                program: "/usr/libexec/revoker".into(),
                timeout_seconds: 1,
                fail_closed: false,
            })
        );
        assert_eq!(
            load("RevokerProgram=/usr/libexec/revoker RevokerTimeout=60s RevokerFailClosed=true")?
                .cluster
                .params
                .node
                .tenants[0]
                .withdrawal,
            Some(CredentialWithdrawal {
                program: "/usr/libexec/revoker".into(),
                timeout_seconds: 60,
                fail_closed: true,
            })
        );

        for bad in [
            "RevokerTimeout=5",
            "RevokerFailClosed=false",
            "RevokerTimeout=5 RevokerFailClosed=true",
            "RevokerProgram=relative/revoker",
            "RevokerProgram=/usr/libexec/revoker RevokerTimeout=0",
            "RevokerProgram=/usr/libexec/revoker RevokerTimeout=61",
            "RevokerProgram=/usr/libexec/revoker RevokerTimeout=2m",
            "RevokerProgram=/usr/libexec/revoker RevokerTimeout=70000",
            "RevokerProgram=/usr/libexec/revoker RevokerTimeout=-1",
            "RevokerProgram=/usr/libexec/revoker RevokerTimeout=abc",
            "RevokerProgram=/usr/libexec/revoker RevokerFailClosed=maybe",
            "RevokerProgram=/a RevokerProgram=/b",
            "RevokerProgram=/a RevokerTimeout=5 RevokerTimeout=6",
            "RevokerProgram=/a RevokerFailClosed=true RevokerFailClosed=false",
        ] {
            assert!(load(bad).is_err(), "expected error for {bad}");
        }
        Ok(())
    }
}
