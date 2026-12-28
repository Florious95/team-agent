use super::{check_path, client, option, positions, remote_path, usage, CliError, ExitCode, Failure};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs, io,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Node {
    pub ssh_target: String,
    // A required nullable field, not a missing field.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub workspace: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    schema_version: u32,
    nodes: BTreeMap<String, Node>,
}

pub(super) fn check_name(name: &str) -> Result<(), CliError> {
    if name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        Ok(())
    } else {
        Err(usage("invalid node name: use 1-64 letters, digits, dots, underscores or hyphens, starting with a letter or digit"))
    }
}

fn valid_target(target: &str) -> bool {
    if target.is_empty()
        || target.starts_with('-')
        || target.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let url = target.strip_prefix("ssh://");
    let address = url.unwrap_or(target);
    if address.contains('/') {
        return false;
    }
    let host = match address.split_once('@') {
        Some((user, host)) if !user.is_empty() && !user.contains(':') && !host.contains('@') => host,
        Some(_) => return false,
        None => address,
    };
    let (host, port) = if let Some(ip) = host.strip_prefix('[') {
        let Some((ip, tail)) = ip.split_once(']') else {
            return false;
        };
        if ip.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        match tail {
            "" => (ip, None),
            _ if tail.starts_with(':') => (ip, Some(&tail[1..])),
            _ => return false,
        }
    } else {
        host.split_once(':').map_or((host, None), |(host, port)| (host, Some(port)))
    };
    !host.is_empty() && port.is_none_or(|p| url.is_some() && p.parse::<u16>().is_ok_and(|n| n > 0))
}

fn invalid(path: &Path) -> Failure {
    Failure::new(
        "node_config_invalid",
        format!("Cannot use {}.", path.display()),
        "Check the node registry format and permissions.",
    )
}

fn path(workspace: &Path) -> PathBuf {
    workspace.join(".team/nodes.json")
}

fn read(path: &Path) -> Result<Registry, Failure> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Registry { schema_version: 1, nodes: BTreeMap::new() })
        }
        Err(_) => return Err(invalid(path)),
    };
    let registry: Registry = serde_json::from_slice(&bytes).map_err(|_| invalid(path))?;
    if registry.schema_version != 1
        || registry.nodes.iter().any(|(name, n)| {
            check_name(name).is_err()
                || !valid_target(&n.ssh_target)
                || !n.workspace.as_deref().is_none_or(remote_path)
        })
    {
        return Err(invalid(path));
    }
    Ok(registry)
}

pub(super) fn private_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.write(true).create_new(true).open(path)
}

pub(super) fn save(path: &Path, registry: &impl Serialize) -> io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", client::nonce()));
    let mut file = private_file(&temp)?;
    let result = (|| {
        serde_json::to_writer_pretty(&mut file, &registry)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

impl Registry {
    fn first_alias(&self, target: &str) -> Option<&String> {
        self.nodes.iter().find_map(|(name, n)| (n.ssh_target == target).then_some(name))
    }

    fn missing(&self, name: &str) -> Failure {
        let names = self.nodes.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
        Failure::new(
            "node_not_found",
            format!("No node named {name}. Registered nodes: [{names}]."),
            "Nodes are registered per workspace. Run team-agent node list or team-agent node add NAME SSH_TARGET [--workspace REMOTE_DIR].",
        )
    }
}

pub(super) fn lookup(workspace: &Path, name: &str) -> Result<Node, Failure> {
    let mut registry = read(&path(workspace))?;
    registry.nodes.remove(name).ok_or_else(|| registry.missing(name))
}

pub(super) fn registered_name(workspace: &Path, target: &str, preferred: &str) -> Option<String> {
    let registry = read(&path(workspace)).ok()?;
    if registry.nodes.get(preferred).is_some_and(|n| n.ssh_target == target) {
        Some(preferred.to_owned())
    } else {
        registry.first_alias(target).cloned()
    }
}

pub(super) fn lock(workspace: &Path) -> Result<fs::File, Failure> {
    let path = path(workspace);
    let dir = path.parent().ok_or_else(|| invalid(&path))?;
    fs::create_dir_all(dir).map_err(|_| invalid(&path))?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("nodes.lock"))
        .map_err(|_| invalid(&path))?;
    lock.lock().map_err(|_| invalid(&path))?;
    Ok(lock)
}

fn update(workspace: &Path, name: &str, node: Option<Node>) -> Result<Value, Failure> {
    let path = path(workspace);
    let _lock = lock(workspace)?;
    let mut registry = read(&path)?;
    let mut last_target = None;
    let receipt = if let Some(node) = node {
        let previous = registry.nodes.get(name);
        if previous.is_some_and(|n| n != &node) {
            return Err(Failure::new(
                "node_exists",
                format!("Node {name} already has different settings."),
                format!("Run team-agent node remove {name} first."),
            ));
        }
        let version = client::verify(&node.ssh_target)?;
        let status = if previous.is_some() { "unchanged" } else { "added" };
        let receipt = json!({"ok": true, "status": status, "node": name, "ssh_target": node.ssh_target, "workspace": node.workspace, "version":version});
        if previous.is_some() {
            return Ok(receipt);
        }
        registry.nodes.insert(name.into(), node);
        receipt
    } else {
        let removed = registry.nodes.remove(name).ok_or_else(|| registry.missing(name))?;
        if registry.first_alias(&removed.ssh_target).is_none() {
            last_target = Some(removed.ssh_target);
        }
        json!({"ok":true, "status":"removed", "node":name})
    };
    save(&path, &registry).map_err(|_| invalid(&path))?;
    if let Some(target) = last_target {
        let residuals = super::returns::stop(
            workspace,
            |route| route.target == target,
            std::time::Duration::from_secs(10),
        );
        if !residuals.is_empty() {
            return Ok(
                json!({"ok":false, "status":"failed","node":name, "residuals":{"processes":residuals}}),
            );
        }
    }
    Ok(receipt)
}

fn list(workspace: &Path) -> Result<Value, Failure> {
    let registry = read(&path(workspace))?;
    let nodes: Vec<_> = registry
        .nodes
        .into_iter()
        .map(|(name, n)| json!({"name":name,"ssh_target":n.ssh_target,"workspace":n.workspace}))
        .collect();
    Ok(json!({"ok":true,"nodes":nodes}))
}

pub(super) fn manage(local: &Path, args: &[String], as_json: bool) -> Result<ExitCode, CliError> {
    let words = positions(args).map(|i| args[i].as_str()).collect::<Vec<_>>();
    let workspace = option(args, "--workspace");
    let result = match words.as_slice() {
        ["list"] if workspace.is_none() => list(local),
        ["remove", name] if workspace.is_none() => {
            check_name(name)?;
            update(local, name, None)
        }
        ["add", name, target] => {
            check_name(name)?;
            if !valid_target(target) {
                return Err(usage("invalid SSH_TARGET; use a host alias, user@host or ssh://[user@]host[:port] without a password"));
            }
            if let Some(path) = workspace {
                check_path(path)?;
            }
            update(
                local,
                name,
                Some(Node { ssh_target: target.to_string(), workspace: workspace.map(str::to_string) }),
            )
        }
        _ => return Err(usage(
            "Use team-agent node add NAME SSH_TARGET [--workspace REMOTE_DIR], node list or node remove NAME",
        )),
    };
    let value = match result {
        Ok(value) => value,
        Err(failure) => return Ok(failure.emit(words.get(1).copied().unwrap_or_default(), as_json, false)),
    };
    if as_json {
        println!("{value}");
    } else if let Some(nodes) = value["nodes"].as_array() {
        if nodes.is_empty() {
            println!("No nodes. Use team-agent node add NAME SSH_TARGET [--workspace REMOTE_DIR].");
        }
        for n in nodes {
            println!(
                "{}\t{}\t{}",
                n["name"].as_str().unwrap_or_default(),
                n["ssh_target"].as_str().unwrap_or_default(),
                n["workspace"].as_str().unwrap_or("-")
            );
        }
    } else {
        println!("Node {} {}.", words[1], value["status"].as_str().unwrap_or_default());
    }
    Ok(if value["ok"] == false { ExitCode::Error } else { ExitCode::Ok })
}
