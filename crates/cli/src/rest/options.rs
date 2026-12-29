//! The command line of `slurmrestd`, and what its environment variables stand for.

use std::path::PathBuf;

use crate::Stop;
use crate::args::{self, Args};

const CMD: &str = "slurmrestd";

const OPTIONS: &str = "auth=a parsers=d file=f group=g help:h plugins=s threads=t user=u \
verbose:v version:V max-connections= generate-openapi-spec:";

const HELP: &str = "\
Usage: slurmrestd [OPTIONS] [[HOST]:PORT | unix:PATH]...

The REST interface of Slurm, as `purr rest` too. Without an address it serves what comes in on
standard input, as inetd and systemd's socket activation hand it over.

  -a LIST                  who is believed: rest_auth/local (the kernel, for a Unix socket)
                           and rest_auth/jwt (tokens); both by default
      --max-connections=N  served at a time (default 512)
      --generate-openapi-spec
                           print the description of the paths and leave
  -h, --help               this text
  -V, --version            the version

Traffic is not encrypted: put a proxy that speaks TLS in front of a network address.
-d, -f, -s, -t and -v are accepted and have no effect.
";

/// Who is believed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Auth {
    /// The kernel, for the other end of a Unix socket.
    pub(super) local: bool,
    /// Tokens.
    pub(super) jwt: bool,
}

/// Where to listen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Listen {
    Unix(PathBuf),
    /// `[host]:port`.
    Tcp(String),
}

#[derive(Debug)]
pub(super) struct Options {
    /// Empty: what comes in on standard input is served.
    pub(super) listen: Vec<Listen>,
    pub(super) auth: Auth,
    pub(super) most: usize,
    /// Only the description is asked for.
    pub(super) spec: bool,
}

fn fail(what: impl std::fmt::Display) -> Stop {
    Stop::error(CMD, what)
}

/// One address as it is written.
fn address(word: &str) -> Result<Listen, Stop> {
    if let Some(path) = word.strip_prefix("unix:") {
        // Both `unix:/run/x` and `unix:///run/x` are used.
        let path = path.strip_prefix("//").unwrap_or(path);
        if path.is_empty() {
            return Err(fail(format_args!("no path in {word}")));
        }
        return Ok(Listen::Unix(path.into()));
    }
    if word.starts_with("https://") {
        let why = "there is no TLS here: put a proxy that speaks it in front";
        return Err(fail(format_args!("{word}: {why}")));
    }
    let bare = word.strip_prefix("http://").unwrap_or(word);
    let port = bare.rsplit_once(':').map(|(_, port)| port);
    if port.is_none_or(|p| p.parse::<u16>().is_err()) {
        return Err(fail(format_args!(
            "{word} is neither [HOST]:PORT nor unix:PATH"
        )));
    }
    Ok(Listen::Tcp(bare.to_owned()))
}

fn auth(list: &str) -> Result<Auth, Stop> {
    let mut auth = Auth {
        local: false,
        jwt: false,
    };
    for name in args::items(Some(list)) {
        match name.strip_prefix("rest_auth/").unwrap_or(name) {
            "local" => auth.local = true,
            "jwt" => auth.jwt = true,
            "list" => {
                let all = "rest_auth/local\nrest_auth/jwt\n";
                return Err(Stop::Print(all.to_owned()));
            }
            _ => return Err(fail(format_args!("there is no {name}"))),
        }
    }
    Ok(auth)
}

pub(super) fn parse(
    args: Vec<String>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Options, Stop> {
    let args = Args::command(CMD, OPTIONS, HELP, args, &[])?;
    for (name, lists) in [
        ("parsers", "data_parser/v0.0.44\n"),
        ("plugins", "openapi/slurmctld\nopenapi/slurmdbd\n"),
    ] {
        if args.get(name) == Some("list") {
            return Err(Stop::Print(lists.to_owned()));
        }
    }
    if args.has("user") || args.has("group") {
        let why = "-u and -g are not supported: start the server as the user it is to be";
        return Err(fail(why));
    }
    let listen = if args.operands.is_empty() {
        let list = env("SLURMRESTD_LISTEN");
        args::items(list.as_deref())
            .map(address)
            .collect::<Result<_, _>>()?
    } else {
        args.operands
            .iter()
            .map(|word| address(word))
            .collect::<Result<_, _>>()?
    };
    let given = args.get("auth").map(str::to_owned);
    let chosen = given.or_else(|| env("SLURMRESTD_AUTH_TYPES"));
    let auth = chosen.as_deref().map(auth).transpose()?.unwrap_or(Auth {
        local: true,
        jwt: true,
    });
    let given = args.get("max-connections").map(str::to_owned);
    let most = given.or_else(|| env("SLURMRESTD_MAX_CONNECTIONS"));
    let most = match most {
        Some(n) => {
            let bad = || fail(format_args!("Invalid number of connections: {n}"));
            n.parse().ok().filter(|n| *n > 0).ok_or_else(bad)?
        }
        None => 512,
    };
    Ok(Options {
        listen,
        auth,
        most,
        spec: args.has("generate-openapi-spec"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(line: &str, env: &[(&str, &str)]) -> Result<Options, Stop> {
        let args = line.split_whitespace().map(str::to_owned).collect();
        let var = |name: &str| {
            let found = env.iter().find(|e| e.0 == name);
            found.map(|e| e.1.to_owned())
        };
        parse(args, &var)
    }

    #[test]
    fn addresses_are_read_as_slurm_writes_them() {
        let options = read(
            "unix:/run/r.sock unix:///run/s.sock :8080 [::1]:6820 localhost:1",
            &[],
        )
        .unwrap();
        let unix = |p: &str| Listen::Unix(p.into());
        let tcp = |a: &str| Listen::Tcp(a.to_owned());
        assert_eq!(
            options.listen,
            [
                unix("/run/r.sock"),
                unix("/run/s.sock"),
                tcp(":8080"),
                tcp("[::1]:6820"),
                tcp("localhost:1"),
            ]
        );
        for wrong in ["8080", "https://x:1", "unix:", "host:port", "host:70000"] {
            assert!(read(wrong, &[]).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_environment_says_what_the_line_does_not() {
        let env = [
            ("SLURMRESTD_LISTEN", "unix:/a,:2"),
            ("SLURMRESTD_AUTH_TYPES", "rest_auth/jwt"),
            ("SLURMRESTD_MAX_CONNECTIONS", "7"),
        ];
        let options = read("", &env).unwrap();
        assert_eq!(options.listen.len(), 2);
        assert_eq!((options.auth.local, options.auth.jwt), (false, true));
        assert_eq!(options.most, 7);
        let options = read("-a local --max-connections 9 :3", &env).unwrap();
        assert_eq!(options.listen, [Listen::Tcp(":3".to_owned())]);
        assert_eq!((options.auth.local, options.auth.jwt), (true, false));
        assert_eq!(options.most, 9);
        assert!(read("-u nobody :1", &[]).is_err());
        assert!(read("-a rest_auth/munge :1", &[]).is_err());
    }
}
