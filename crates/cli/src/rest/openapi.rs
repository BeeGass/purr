//! The description of the paths, for `/openapi/v3`: every path, its parameters and the body
//! it reads. The documents that are returned are those of `--json`.

use super::route::{ROUTES, Route, VERSION};
use crate::json::Json;

/// A field of a request body and its type: `s` string, `S` list of strings, `i` integer, `n`
/// Slurm's number that may be unset or infinite, `b` boolean, or a schema.
type Field = (&'static str, &'static str);

const JOB: &[Field] = &[
    ("account", "s"),
    ("argv", "S"),
    ("array", "s"),
    ("begin_time", "n"),
    ("burst_buffer", "s"),
    ("comment", "s"),
    ("constraints", "s"),
    ("container", "s"),
    ("container_id", "s"),
    ("contiguous", "b"),
    ("core_specification", "i"),
    ("cores_per_socket", "i"),
    ("cpu_frequency", "s"),
    ("cpus_per_task", "i"),
    ("cpus_per_tres", "s"),
    ("current_working_directory", "s"),
    ("deadline", "i"),
    ("delay_boot", "i"),
    ("dependency", "s"),
    ("distribution", "s"),
    ("environment", "S"),
    ("excluded_nodes", "S"),
    ("extra", "s"),
    ("hold", "b"),
    ("kill_on_node_fail", "b"),
    ("kill_warning_delay", "n"),
    ("kill_warning_flags", "S"),
    ("kill_warning_signal", "s"),
    ("licenses", "s"),
    ("mail_type", "S"),
    ("mail_user", "s"),
    ("maximum_nodes", "i"),
    ("mcs_label", "s"),
    ("memory_per_cpu", "n"),
    ("memory_per_node", "n"),
    ("memory_per_tres", "s"),
    ("minimum_cpus_per_node", "i"),
    ("minimum_nodes", "i"),
    ("name", "s"),
    ("network", "s"),
    ("nice", "i"),
    ("nodes", "s"),
    ("ntasks_per_tres", "i"),
    ("open_mode", "S"),
    ("overcommit", "b"),
    ("partition", "s"),
    ("prefer", "s"),
    ("priority", "n"),
    ("profile", "S"),
    ("qos", "s"),
    ("reboot", "b"),
    ("required_nodes", "S"),
    ("requeue", "b"),
    ("reservation", "s"),
    ("script", "s"),
    ("shared", "S"),
    ("sockets_per_node", "i"),
    ("standard_error", "s"),
    ("standard_input", "s"),
    ("standard_output", "s"),
    ("tasks", "i"),
    ("tasks_per_core", "i"),
    ("tasks_per_node", "i"),
    ("tasks_per_socket", "i"),
    ("temporary_disk_per_node", "i"),
    ("thread_specification", "i"),
    ("threads_per_core", "i"),
    ("time_limit", "n"),
    ("time_minimum", "n"),
    ("tres_bind", "s"),
    ("tres_freq", "s"),
    ("tres_per_job", "s"),
    ("tres_per_node", "s"),
    ("tres_per_socket", "s"),
    ("tres_per_task", "s"),
    ("wait_all_nodes", "b"),
    ("wckey", "s"),
];

const RESERVATION: &[Field] = &[
    ("accounts", "S"),
    ("burst_buffer", "s"),
    ("comment", "s"),
    ("core_count", "n"),
    ("duration", "n"),
    ("end_time", "n"),
    ("features", "s"),
    ("flags", "S"),
    ("groups", "S"),
    ("licenses", "s"),
    ("max_start_delay", "n"),
    ("name", "s"),
    ("node_count", "n"),
    ("node_list", "S"),
    ("partition", "s"),
    ("start_time", "n"),
    ("tres", "s"),
    ("users", "S"),
];

const SCHEMAS: &[(&str, &[Field])] = &[
    ("job_desc_msg", JOB),
    (
        "job_submit_req",
        &[
            ("script", "s"),
            ("job", "job_desc_msg"),
            ("jobs", "[job_desc_msg"),
        ],
    ),
    (
        "kill_jobs_msg",
        &[
            ("account", "s"),
            ("flags", "S"),
            ("job_name", "s"),
            ("job_state", "S"),
            ("jobs", "S"),
            ("nodes", "S"),
            ("partition", "s"),
            ("qos", "s"),
            ("reservation", "s"),
            ("signal", "s"),
            ("user_id", "s"),
            ("user_name", "s"),
            ("wckey", "s"),
        ],
    ),
    (
        "update_node_msg",
        &[("name", "S"), ("reason", "s"), ("state", "S")],
    ),
    ("update_partition_msg", &[("state", "S")]),
    ("reservation_desc_msg", RESERVATION),
    (
        "reservation_mod_req",
        &[("reservations", "[reservation_desc_msg")],
    ),
];

fn schema(name: &str) -> String {
    format!("#/components/schemas/{VERSION}_{name}")
}

fn kind(j: &mut Json, kind: &str) {
    match kind {
        "s" => j.str("type", "string"),
        "i" => j.str("type", "integer"),
        "b" => j.str("type", "boolean"),
        "S" => {
            j.str("type", "array");
            j.obj("items", |j| j.str("type", "string"));
        }
        "n" => {
            j.str("type", "object");
            j.obj("properties", |j| {
                j.obj("set", |j| j.str("type", "boolean"));
                j.obj("infinite", |j| j.str("type", "boolean"));
                j.obj("number", |j| j.str("type", "integer"));
            });
        }
        list if list.starts_with('[') => {
            j.str("type", "array");
            j.obj("items", |j| j.str("$ref", &schema(&list[1..])));
        }
        one => j.str("$ref", &schema(one)),
    }
}

fn components(j: &mut Json) {
    j.obj("securitySchemes", |j| {
        for (name, header) in [
            ("user", "X-SLURM-USER-NAME"),
            ("token", "X-SLURM-USER-TOKEN"),
        ] {
            j.obj(name, |j| {
                j.str("type", "apiKey");
                j.str("in", "header");
                j.str("name", header);
            });
        }
        j.obj("bearer", |j| {
            j.str("type", "http");
            j.str("scheme", "bearer");
        });
    });
    j.obj("schemas", |j| {
        let response = format!("{VERSION}_openapi_resp");
        j.obj(&response, |j| {
            j.str("type", "object");
            j.obj("properties", |j| {
                j.obj("meta", |j| j.str("type", "object"));
                for (name, fields) in [
                    (
                        "errors",
                        &["description", "error_number", "error", "source"][..],
                    ),
                    ("warnings", &["description", "source"]),
                ] {
                    j.obj(name, |j| {
                        j.str("type", "array");
                        j.obj("items", |j| {
                            j.str("type", "object");
                            j.obj("properties", |j| {
                                for field in fields {
                                    let integer = *field == "error_number";
                                    let kind = if integer { "integer" } else { "string" };
                                    j.obj(field, |j| j.str("type", kind));
                                }
                            });
                        });
                    });
                }
            });
        });
        for (name, fields) in SCHEMAS {
            j.obj(&format!("{VERSION}_{name}"), |j| {
                j.str("type", "object");
                j.obj("properties", |j| {
                    for (field, of) in *fields {
                        j.obj(field, |j| kind(j, of));
                    }
                });
            });
        }
    });
}

fn parameter(j: &mut Json, name: &str, place: &str) {
    j.obj("", |j| {
        j.str("name", name);
        j.str("in", place);
        j.raw("required", place == "path");
        j.obj("schema", |j| j.str("type", "string"));
    });
}

/// The name Slurm's description gives the operation, so that a client made from it has the
/// same functions.
fn operation_id(route: &Route) -> String {
    let api = if route.db { "slurmdb" } else { "slurm" };
    let version = VERSION.replace('.', "");
    let method = route.method.to_ascii_lowercase();
    if route.db && route.path == "qos/{qos}" {
        return format!("{api}_{version}_{method}_single_qos");
    }
    let fixed = route.path.split('/').filter(|p| !p.starts_with('{'));
    let fixed: Vec<&str> = fixed.collect();
    format!("{api}_{version}_{method}_{}", fixed.join("_"))
}

fn operation(j: &mut Json, route: &Route) {
    j.str("summary", route.summary);
    j.str("operationId", &operation_id(route));
    j.strs("tags", [if route.db { "slurmdb" } else { "slurm" }]);
    j.arr("parameters", |j| {
        for part in route.path.split('/') {
            if let Some(name) = part.strip_prefix('{') {
                parameter(j, name.trim_end_matches('}'), "path");
            }
        }
        for name in route.query {
            parameter(j, name, "query");
        }
    });
    if let Some(body) = route.body {
        j.obj("requestBody", |j| {
            j.raw("required", true);
            content(j, &schema(body));
        });
    }
    j.obj("responses", |j| {
        for (status, description) in [("200", "what was asked for"), ("default", "what failed")] {
            j.obj(status, |j| {
                j.str("description", description);
                content(j, &schema("openapi_resp"));
            });
        }
    });
}

fn content(j: &mut Json, schema: &str) {
    j.obj("content", |j| {
        j.obj("application/json", |j| {
            j.obj("schema", |j| j.str("$ref", schema));
        });
    });
}

fn paths(j: &mut Json) {
    let full = |r: &Route| {
        let api = if r.db { "slurmdb" } else { "slurm" };
        format!("/{api}/{VERSION}/{}", r.path)
    };
    let mut told: Vec<String> = Vec::new();
    for route in ROUTES {
        let path = full(route);
        if told.contains(&path) {
            continue;
        }
        j.obj(&path, |j| {
            for other in ROUTES.iter().filter(|r| full(r) == path) {
                j.obj(&other.method.to_ascii_lowercase(), |j| operation(j, other));
            }
        });
        told.push(path);
    }
    for (path, summary, kind) in [
        (
            "/events",
            "what happens in the cluster, as server-sent events",
            "text/event-stream",
        ),
        ("/healthz", "whether the server runs", "text/plain"),
        ("/livez", "whether the server runs", "text/plain"),
        ("/readyz", "whether the controller answers", "text/plain"),
    ] {
        j.obj(path, |j| {
            j.obj("get", |j| {
                j.str("summary", summary);
                j.obj("responses", |j| {
                    j.obj("200", |j| {
                        j.str("description", summary);
                        j.obj("content", |j| j.obj(kind, |_| {}));
                    });
                });
            });
        });
    }
}

pub(super) fn document() -> String {
    Json::document(|j| {
        j.str("openapi", "3.0.3");
        j.obj("info", |j| {
            j.str("title", "purr REST API");
            j.str(
                "description",
                "The REST API of Slurm as purr has it. Native TLS 1.3 is enabled with https:// \
                 listeners plus --tls-cert and --tls-key. OpenAPI path prefixes v0.0.40 through \
                 v0.0.46 are accepted.",
            );
            j.str("version", env!("CARGO_PKG_VERSION"));
        });
        j.obj("components", components);
        j.arr("security", |j| {
            j.obj("", |j| {
                j.arr("user", |_| {});
                j.arr("token", |_| {});
            });
            j.obj("", |j| j.arr("token", |_| {}));
            j.obj("", |j| j.arr("bearer", |_| {}));
        });
        j.obj("paths", paths);
    })
}

#[cfg(test)]
mod tests {
    use purr_net::json::{self, Value};

    use super::*;

    #[test]
    fn the_description_is_json_and_names_every_route() {
        let text = document();
        let Value::Object(top) = json::parse(text.as_bytes()).unwrap() else {
            panic!("an object");
        };
        let paths = &top.iter().find(|m| m.0 == "paths").unwrap().1;
        let mut operations = std::collections::HashSet::new();
        for route in ROUTES {
            assert!(operations.insert(operation_id(route)), "{route:?}");
            let api = if route.db { "slurmdb" } else { "slurm" };
            let path = format!("/{api}/{VERSION}/{}", route.path);
            let entry = paths.get(&path).unwrap_or_else(|| panic!("{path}"));
            let method = route.method.to_ascii_lowercase();
            assert!(entry.get(&method).is_some(), "{method} {path}");
            if let Some(body) = route.body {
                assert!(SCHEMAS.iter().any(|s| s.0 == body), "{body}");
            }
        }
        assert_eq!(operation_id(&ROUTES[0]), "slurm_v0044_get_ping");
    }

    #[test]
    fn every_listed_field_of_a_job_is_read() {
        for (name, of) in JOB {
            let value = match *of {
                "s" => Value::String("gres/gpu=1".into()),
                "S" => Value::Array(vec![Value::String("A=1".into())]),
                "b" => Value::Bool(true),
                _ => Value::Number("1".into()),
            };
            assert!(super::super::submit::reads(name, &value), "{name}");
        }
    }

    #[test]
    fn every_listed_field_of_a_reservation_is_read() {
        for (name, of) in RESERVATION {
            let value = match *of {
                "s" => Value::String("x".into()),
                "S" => Value::Array(vec![Value::String("x".into())]),
                "b" => Value::Bool(true),
                _ => Value::Number("1".into()),
            };
            assert!(
                super::super::objects::reads_reservation(name, &value),
                "{name}"
            );
        }
        for &(name, _) in super::super::objects::RESERVATION_KEYS {
            assert!(
                RESERVATION.iter().any(|(field, _)| *field == name),
                "{name}"
            );
        }
    }
}
