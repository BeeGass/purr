//! The paths there are, what each takes and what serves it. The description of
//! `/openapi/v3` is made from the same table.

use purr_net::json::{self, Value};

use super::auth::Way;
use super::reply::Failure;
use super::{accounting, history, jobs, objects, submit, values, yaml};
use crate::json::{Json, Remark};

/// The versions of the data parser whose paths are answered. What they return is that of
/// [`VERSION`].
pub(super) const VERSIONS: [&str; 7] = [
    "v0.0.40", "v0.0.41", "v0.0.42", "v0.0.43", "v0.0.44", "v0.0.45", "v0.0.46",
];

pub(super) const VERSION: &str = "v0.0.44";

/// One request, as what serves it sees it.
#[derive(Debug)]
pub(super) struct Call {
    pub(super) way: Way,
    /// The parts of the path that stand for something.
    pub(super) args: Vec<String>,
    pub(super) params: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
    pub(super) content_type: Option<String>,
    pub(super) warnings: Vec<Remark>,
    /// The cluster that answered, where it has been asked.
    pub(super) cluster: String,
}

impl Call {
    /// The value of a query parameter; the last one counts.
    pub(super) fn param(&self, name: &str) -> Option<&str> {
        let found = self.params.iter().rev().find(|p| p.0 == name);
        found.map(|p| p.1.as_str()).filter(|v| !v.is_empty())
    }

    /// Something that did not fail but should be known.
    pub(super) fn warn(&mut self, description: impl Into<String>, source: &str) {
        self.warnings.push(Remark {
            description: description.into(),
            source: source.to_owned(),
            ..Remark::default()
        });
    }

    /// The body, which has to be a JSON (or YAML when `Content-Type` is YAML) object.
    pub(super) fn object(&self) -> Result<Vec<(String, Value)>, Failure> {
        let value = if yaml::is_yaml_content_type(self.content_type.as_deref()) {
            yaml::parse_yaml(&self.body)
                .map_err(|e| Failure::bad(format!("the body is not YAML: {e}")))?
        } else {
            json::parse(&self.body)
                .map_err(|e| Failure::bad(format!("the body is not JSON: {e}")))?
        };
        match value {
            Value::Object(members) => Ok(values::once(members)),
            Value::Null
            | Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_) => Err(Failure::bad("the body is not a JSON/YAML object")),
        }
    }
}

pub(super) type Handler = fn(&mut Call, &mut Json) -> Result<(), Failure>;

#[derive(Debug)]
pub(super) struct Route {
    pub(super) method: &'static str,
    /// Below `slurmdb` rather than `slurm`.
    pub(super) db: bool,
    pub(super) path: &'static str,
    pub(super) run: Handler,
    /// The query parameters it reads.
    pub(super) query: &'static [&'static str],
    /// The schema of the body it reads.
    pub(super) body: Option<&'static str>,
    pub(super) summary: &'static str,
}

const fn get(path: &'static str, run: Handler, summary: &'static str) -> Route {
    Route {
        method: "GET",
        db: false,
        path,
        run,
        query: &[],
        body: None,
        summary,
    }
}

const fn post(
    path: &'static str,
    run: Handler,
    body: &'static str,
    summary: &'static str,
) -> Route {
    Route {
        method: "POST",
        body: Some(body),
        ..get(path, run, summary)
    }
}

const fn delete(path: &'static str, run: Handler, summary: &'static str) -> Route {
    Route {
        method: "DELETE",
        ..get(path, run, summary)
    }
}

const fn catalog(
    path: &'static str,
    run: Handler,
    summary: &'static str,
    query: &'static [&'static str],
) -> Route {
    Route {
        db: true,
        query,
        ..get(path, run, summary)
    }
}

const fn db_post(path: &'static str, run: Handler, summary: &'static str) -> Route {
    Route {
        method: "POST",
        db: true,
        path,
        run,
        query: &[],
        body: None,
        summary,
    }
}

const fn db_delete(
    path: &'static str,
    run: Handler,
    summary: &'static str,
    query: &'static [&'static str],
) -> Route {
    Route {
        method: "DELETE",
        db: true,
        path,
        run,
        query,
        body: None,
        summary,
    }
}

/// Fixed paths come before those with a part that stands for something.
pub(super) const ROUTES: &[Route] = &[
    get("ping", objects::ping, "whether the controller answers"),
    get("diag", objects::diag, "what the controller has been doing"),
    get("jobs", jobs::list, "the jobs the controller knows"),
    Route {
        body: Some("kill_jobs_msg"),
        ..delete("jobs", jobs::cancel_many, "cancel or signal jobs")
    },
    post(
        "job/submit",
        submit::submit,
        "job_submit_req",
        "submit a batch job",
    ),
    get("job/{job_id}", jobs::one, "one job"),
    post("job/{job_id}", jobs::update, "job_desc_msg", "change a job"),
    Route {
        query: &["signal", "flags"],
        ..delete("job/{job_id}", jobs::cancel, "cancel or signal a job")
    },
    get("nodes", objects::nodes, "all nodes"),
    post(
        "nodes",
        objects::update_nodes,
        "update_node_msg",
        "drain, down or resume nodes",
    ),
    get("node/{node_name}", objects::node, "one node"),
    post(
        "node/{node_name}",
        objects::update_node,
        "update_node_msg",
        "drain, down or resume a node",
    ),
    get("partitions", objects::partitions, "all partitions"),
    get(
        "partition/{partition_name}",
        objects::partition,
        "one partition",
    ),
    post(
        "partition/{partition_name}",
        objects::update_partition,
        "update_partition_msg",
        "change a partition's state",
    ),
    get("topology", objects::topology, "network topology"),
    get("reservations", objects::reservations, "all reservations"),
    post(
        "reservations",
        objects::reserve_many,
        "reservation_mod_req",
        "create or change reservations",
    ),
    post(
        "reservation",
        objects::reserve,
        "reservation_desc_msg",
        "create or change a reservation",
    ),
    get(
        "reservation/{reservation_name}",
        objects::reservation,
        "one reservation",
    ),
    delete(
        "reservation/{reservation_name}",
        objects::unreserve,
        "delete a reservation",
    ),
    get("licenses", objects::licenses, "the licences"),
    Route {
        query: accounting::SHARES,
        ..get("shares", accounting::shares, "fair shares by association")
    },
    catalog(
        "accounts",
        accounting::accounts,
        "accounts",
        accounting::ACCOUNT,
    ),
    db_post("accounts", accounting::add_accounts, "create accounts"),
    catalog(
        "account/{account_name}",
        accounting::accounts,
        "one account",
        accounting::ACCOUNT,
    ),
    db_delete(
        "account/{account_name}",
        accounting::delete_account,
        "delete an account",
        &[],
    ),
    catalog(
        "associations",
        accounting::associations,
        "associations",
        accounting::ASSOC,
    ),
    db_post(
        "associations",
        accounting::add_associations,
        "create or update associations",
    ),
    db_delete(
        "associations",
        accounting::delete_associations,
        "delete associations",
        accounting::ASSOC,
    ),
    catalog(
        "association",
        accounting::association,
        "one association",
        accounting::ASSOC,
    ),
    db_delete(
        "association",
        accounting::delete_associations,
        "delete an association",
        accounting::ASSOC,
    ),
    catalog(
        "qos",
        accounting::qos,
        "qualities of service",
        accounting::QOS,
    ),
    db_post(
        "qos",
        accounting::add_qos,
        "create or update qualities of service",
    ),
    catalog(
        "qos/{qos}",
        accounting::qos,
        "one quality of service",
        accounting::QOS,
    ),
    db_delete(
        "qos/{qos}",
        accounting::delete_qos,
        "delete a quality of service",
        &[],
    ),
    catalog(
        "tres",
        accounting::resources,
        "trackable resources",
        accounting::TRES,
    ),
    catalog(
        "clusters",
        accounting::clusters,
        "clusters",
        accounting::CLUSTER,
    ),
    catalog(
        "cluster/{cluster_name}",
        accounting::clusters,
        "one cluster",
        accounting::CLUSTER,
    ),
    catalog("users", accounting::users, "users", accounting::USER),
    db_post("users", accounting::add_users, "create users"),
    catalog(
        "user/{user_name}",
        accounting::users,
        "one user",
        accounting::USER,
    ),
    db_delete(
        "user/{user_name}",
        accounting::delete_user,
        "delete a user",
        &[],
    ),
    catalog(
        "wckeys",
        accounting::wckeys,
        "workload characterization keys",
        accounting::WCKEY,
    ),
    db_post(
        "wckeys",
        accounting::post_wckeys,
        "create workload characterization keys",
    ),
    db_delete(
        "wckeys",
        accounting::delete_wckeys,
        "delete workload characterization keys",
        accounting::WCKEY,
    ),
    catalog(
        "config",
        accounting::config,
        "accounting configuration",
        &[],
    ),
    get(
        "reconfigure",
        objects::reconfigure,
        "read the configuration again",
    ),
    Route {
        method: "POST",
        ..get(
            "reconfigure",
            objects::reconfigure,
            "read the configuration again",
        )
    },
    Route {
        db: true,
        query: &history::QUERY,
        ..get("jobs", history::jobs, "jobs of the accounting records")
    },
    Route {
        db: true,
        ..get(
            "job/{job_id}",
            history::job,
            "one job of the accounting records",
        )
    },
];

/// What a path leads to.
#[derive(Debug)]
pub(super) enum Found {
    Route(&'static Route, Vec<String>),
    /// The path is there, for these methods.
    OtherMethods(Vec<&'static str>),
    Nothing,
}

/// The arguments of `path` if `segments` match its pattern.
fn matched(path: &str, segments: &[String]) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut given = segments.iter();
    for part in path.split('/') {
        let segment = given.next()?;
        if part.starts_with('{') {
            args.push(segment.clone());
        } else if part != segment {
            return None;
        }
    }
    given.next().is_none().then_some(args)
}

pub(super) fn find(method: &str, segments: &[String]) -> Found {
    let [root, version, rest @ ..] = segments else {
        return Found::Nothing;
    };
    let db = match root.as_str() {
        "slurm" => false,
        "slurmdb" => true,
        _ => return Found::Nothing,
    };
    if !VERSIONS.contains(&version.as_str()) {
        return Found::Nothing;
    }
    let mut others = Vec::new();
    let of_kind = ROUTES.iter().filter(|r| r.db == db);
    for route in of_kind {
        let Some(args) = matched(route.path, rest) else {
            continue;
        };
        if route.method == method {
            return Found::Route(route, args);
        }
        // A fixed path hides what would take its place in one with a variable part.
        if !others.contains(&route.method) {
            others.push(route.method);
        }
        if !route.path.contains('{') && route.path.contains('/') {
            break;
        }
    }
    if others.is_empty() {
        Found::Nothing
    } else {
        Found::OtherMethods(others)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_path(method: &str, path: &str) -> Found {
        let segments: Vec<String> = path.split('/').map(str::to_owned).collect();
        find(method, &segments)
    }

    fn summary(method: &str, path: &str) -> (&'static str, Vec<String>) {
        match find_path(method, path) {
            Found::Route(route, args) => (route.summary, args),
            other => panic!("{method} {path}: {other:?}"),
        }
    }

    #[test]
    fn every_route_is_found_by_its_own_path() {
        for route in ROUTES {
            let root = if route.db { "slurmdb" } else { "slurm" };
            let path = route.path.replace(['{', '}'], "");
            let (found, _) = summary(route.method, &format!("{root}/{VERSION}/{path}"));
            assert_eq!(found, route.summary, "{} {path}", route.method);
        }
    }

    #[test]
    fn versions_methods_and_fixed_paths() {
        assert_eq!(
            summary("GET", "slurm/v0.0.40/ping").0,
            "whether the controller answers"
        );
        let args = summary("GET", "slurm/v0.0.41/job/12_3").1;
        assert_eq!(args, ["12_3"]);
        assert_eq!(
            summary("POST", "slurm/v0.0.46/job/submit").0,
            "submit a batch job"
        );
        // `submit` is no job id.
        let Found::OtherMethods(methods) = find_path("DELETE", "slurm/v0.0.44/job/submit") else {
            panic!("a fixed path is not a job");
        };
        assert_eq!(methods, ["POST"]);
        for nothing in [
            "slurm/v0.0.39/ping",
            "slurm/v0.0.44/pings",
            "slurm/v0.0.44",
            "slurm/v0.0.44/job/1/2",
            "slurmx/v0.0.44/ping",
            "slurmdb/v0.0.44/ping",
        ] {
            assert!(
                matches!(find_path("GET", nothing), Found::Nothing),
                "{nothing}"
            );
        }
        let Found::OtherMethods(methods) = find_path("PUT", "slurm/v0.0.44/job/1") else {
            panic!("the path is there");
        };
        assert_eq!(methods, ["GET", "POST", "DELETE"]);
    }
}
