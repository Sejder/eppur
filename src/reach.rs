use crate::lock::Lock;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The host and port a flake reference is fetched from over http(s). ssh is
/// left out: ~/.ssh/config may send it elsewhere (an alias, another port, a
/// jump host), which a plain connection would not follow.
pub fn endpoint(reference: &Value) -> Option<(String, u16)> {
    let field = |k: &str| reference[k].as_str();
    match field("type")? {
        "github" => Some((field("host").unwrap_or("github.com").to_string(), 443)),
        "gitlab" => Some((field("host").unwrap_or("gitlab.com").to_string(), 443)),
        "sourcehut" => Some((field("host").unwrap_or("git.sr.ht").to_string(), 443)),
        "git" | "tarball" | "file" | "mercurial" | "hg" => url_endpoint(field("url")?),
        _ => None,
    }
}

fn url_endpoint(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let default = match scheme.rsplit('+').next()? {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let (host, port) = if let Some(v6) = host_port.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        (host, after.strip_prefix(':'))
    } else {
        match host_port.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (host_port, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port = match port {
        Some(p) => p.parse().ok()?,
        None => default,
    };
    Some((host.to_string(), port))
}

/// Where a root input is fetched from: flake.nix's reference, or the locked
/// one when that goes through the registry.
fn input_endpoint(lock: &Lock, input: &str) -> Option<(String, u16)> {
    lock.original(input)
        .and_then(|o| endpoint(&o))
        .or_else(|| lock.locked(input).and_then(|l| endpoint(&l)))
}

/// Whether any address of the host takes a connection by `deadline`, all
/// addresses tried at once as a browser would, so a dead IPv6 route does not
/// use up the time IPv4 needs.
fn connects(host: &str, port: u16, deadline: Instant) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    let (tx, rx) = mpsc::channel();
    for addr in addrs {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(TcpStream::connect_timeout(&addr, left).is_ok());
        });
    }
    drop(tx);
    rx.iter().any(|up| up)
}

/// The endpoints that do not take a TCP connection within `timeout`, tried
/// at once. A name that does not resolve in time counts as unreachable; its
/// lookup is left to finish on its own.
fn unreachable(endpoints: BTreeSet<(String, u16)>, timeout: Duration) -> BTreeSet<(String, u16)> {
    let deadline = Instant::now() + timeout;
    let (tx, rx) = mpsc::channel();
    for ep in &endpoints {
        let tx = tx.clone();
        let ep = ep.clone();
        std::thread::spawn(move || {
            let up = connects(&ep.0, ep.1, deadline);
            let _ = tx.send((ep, up));
        });
    }
    drop(tx);
    let deadline = deadline + Duration::from_millis(500);
    let mut down = endpoints;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok((ep, true)) => {
                down.remove(&ep);
            }
            Ok((_, false)) => {}
            Err(_) => break,
        }
    }
    down
}

/// Whether nix fetches through a proxy, which a direct connection says
/// nothing about.
pub fn proxied() -> bool {
    ["https_proxy", "http_proxy", "all_proxy"].iter().any(|v| {
        [v.to_string(), v.to_uppercase()]
            .iter()
            .any(|k| std::env::var_os(k).is_some_and(|x| !x.is_empty()))
    })
}

/// What to update when some inputs cannot be reached.
pub struct Plan {
    /// The inputs to hand nix flake update.
    pub update: Vec<String>,
    /// Inputs left at their locked revision, by the endpoint that did not
    /// answer.
    pub skipped: BTreeMap<String, Vec<String>>,
}

/// Probe the hosts of the inputs an update would fetch (all root inputs
/// when `inputs` is empty) and plan around those that do not answer. None
/// when every one does, or nothing is fetched over http(s).
pub fn plan(lock: &Lock, inputs: &[String], timeout: Duration) -> Option<Plan> {
    let wanted: Vec<String> = if inputs.is_empty() {
        lock.inputs()
            .into_iter()
            .filter(|i| lock.is_direct(i))
            .collect()
    } else {
        inputs.to_vec()
    };
    let endpoints: BTreeMap<&String, (String, u16)> = wanted
        .iter()
        .filter_map(|i| input_endpoint(lock, i).map(|ep| (i, ep)))
        .collect();
    let down = unreachable(endpoints.values().cloned().collect(), timeout);
    if down.is_empty() {
        return None;
    }
    let mut skipped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut update = Vec::new();
    for input in &wanted {
        match endpoints.get(input).filter(|ep| down.contains(ep)) {
            Some((host, port)) => skipped
                .entry(format!("{host}:{port}"))
                .or_default()
                .push(input.clone()),
            None => update.push(input.clone()),
        }
    }
    Some(Plan { update, skipped })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ep(v: Value) -> Option<(String, u16)> {
        endpoint(&v)
    }

    #[test]
    fn forges() {
        assert_eq!(
            ep(json!({"type":"github","owner":"a","repo":"b"})),
            Some(("github.com".into(), 443))
        );
        assert_eq!(
            ep(json!({"type":"gitlab","owner":"a","repo":"b","host":"git.example.org"})),
            Some(("git.example.org".into(), 443))
        );
    }

    #[test]
    fn urls() {
        assert_eq!(
            ep(json!({"type":"git","url":"https://gitlab.sejder.dev/Sejder/nix-secrets.git"})),
            Some(("gitlab.sejder.dev".into(), 443))
        );
        assert_eq!(
            ep(json!({"type":"git","url":"git+https://user@host.example:8443/x"})),
            Some(("host.example".into(), 8443))
        );
        assert_eq!(
            ep(json!({"type":"tarball","url":"http://[::1]:8080/a.tar.gz"})),
            Some(("::1".into(), 8080))
        );
        assert_eq!(
            ep(json!({"type":"tarball","url":"https://channels.nixos.org/x.tar.zst?y=1"})),
            Some(("channels.nixos.org".into(), 443))
        );
    }

    #[test]
    fn local_ssh_and_registry_references_are_not_probed() {
        assert_eq!(
            ep(json!({"type":"git","url":"ssh://git@host.example/x.git"})),
            None
        );
        assert_eq!(
            ep(json!({"type":"git","url":"git@host.example:x/y.git"})),
            None
        );
        assert_eq!(ep(json!({"type":"path","path":"/x"})), None);
        assert_eq!(ep(json!({"type":"git","url":"file:///home/x"})), None);
        assert_eq!(ep(json!({"type":"indirect","id":"nixpkgs"})), None);
    }

    #[test]
    fn plans_around_a_host_that_does_not_answer() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let up = listener.local_addr().unwrap().port();
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let lock = Lock::from_bytes(
            format!(
                r#"{{"nodes":{{
                  "a":{{"original":{{"type":"tarball","url":"http://127.0.0.1:{up}/a"}}}},
                  "b":{{"original":{{"type":"git","url":"http://127.0.0.1:{closed}/b"}}}},
                  "c":{{"original":{{"type":"path","path":"/c"}}}},
                  "root":{{"inputs":{{"a":"a","b":"b","c":"c","d":["a"]}}}}
                }},"root":"root"}}"#
            )
            .into_bytes(),
        )
        .unwrap();
        let planned = plan(&lock, &[], Duration::from_secs(2)).unwrap();
        let mut update = planned.update.clone();
        update.sort();
        assert_eq!(update, ["a", "c"]);
        assert_eq!(
            planned.skipped.get(&format!("127.0.0.1:{closed}")).unwrap(),
            &["b"]
        );
        assert!(plan(&lock, &["a".into()], Duration::from_secs(2)).is_none());
    }
}
